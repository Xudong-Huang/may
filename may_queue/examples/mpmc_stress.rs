//! Long-running high-contention stress test for `mpmc::Queue` and
//! `crossbeam_queue::SegQueue`.
//!
//! The example runs producers, consumers (mixing `pop` and `bulk_pop`), and
//! `len`/`is_empty` observers against one shared queue. Every value carries a
//! magic tag, producer id, sequence number, random payload, and checksum; the
//! example verifies them on every pop and, at the end of a finite run, checks
//! per-producer counts/sums and value-drop accounting.
//!
//! The default backend is `may` (`may_queue::mpmc::Queue`); pass
//! `--backend crossbeam` to stress `crossbeam_queue::SegQueue`.
//!
//! Run:
//!
//! ```sh
//! cargo run --release -p may_queue --example mpmc_stress -- --seconds 604800
//! ```
//!
//! `--seconds 0` runs until interrupted. Status lines are printed every
//! `--status-interval` seconds; stalls print a full per-worker snapshot; any
//! validation failure or panic prints a detailed report (and writes
//! `mpmc_stress_failure.log`) before exiting with status 1.

use smallvec::SmallVec;
use std::fmt::Write as FmtWrite;
use std::io::Write as IoWrite;
use std::panic;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_utils::CachePadded;

const MAX_OBSERVERS: usize = 16;

const MAGIC: u64 = 0x4d50_4d43_5155_4555; // "MPMCQUEU"

const OP_PUSH: u64 = 0;
const OP_POP: u64 = 1;
const OP_BULK: u64 = 2;
const OP_LEN: u64 = 3;
const OP_EXIT: u64 = 4;
const OP_NONE: u64 = u64::MAX;

static PANICKED: AtomicBool = AtomicBool::new(false);
static PANIC_INFO: Mutex<Option<String>> = Mutex::new(None);

thread_local! {
    static THREAD_DROPS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[inline]
fn take_thread_drops() -> u64 {
    THREAD_DROPS.with(|c| c.replace(0))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

const BULK_BATCH: usize = 64;

/// Check the queue length for backpressure once every this many pushes.
const LEN_CHECK_INTERVAL: u64 = 1000;

/// Poll iterations to spin before backing off with a sleep.
const SPIN_LIMIT: usize = 64;

/// Sleep interval once the spin budget is exhausted.
const SLEEP_BACKOFF: Duration = Duration::from_micros(50);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BackendKind {
    May,
    SegQueue,
}

impl BackendKind {
    fn name(self) -> &'static str {
        match self {
            BackendKind::May => "may",
            BackendKind::SegQueue => "crossbeam",
        }
    }
}

enum Backend<T> {
    May(may_queue::mpmc::Queue<T>),
    SegQueue(crossbeam_queue::SegQueue<T>),
}

impl<T> Backend<T> {
    fn new(kind: BackendKind) -> Self {
        match kind {
            BackendKind::May => Backend::May(may_queue::mpmc::Queue::new()),
            BackendKind::SegQueue => Backend::SegQueue(crossbeam_queue::SegQueue::new()),
        }
    }

    #[inline]
    fn push(&self, v: T) {
        match self {
            Backend::May(q) => q.push(v),
            Backend::SegQueue(q) => q.push(v),
        }
    }

    #[inline]
    fn pop(&self) -> Option<T> {
        match self {
            Backend::May(q) => q.pop(),
            Backend::SegQueue(q) => q.pop(),
        }
    }

    #[inline]
    fn bulk_pop(&self) -> SmallVec<[T; BULK_BATCH]> {
        match self {
            Backend::May(q) => q.bulk_pop(),
            Backend::SegQueue(q) => {
                let mut batch = SmallVec::new();
                if let Some(v) = q.pop() {
                    batch.push(v);
                }
                batch
            }
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            Backend::May(q) => q.len(),
            Backend::SegQueue(q) => q.len(),
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        match self {
            Backend::May(q) => q.is_empty(),
            Backend::SegQueue(q) => q.is_empty(),
        }
    }
}

fn op_name(op: u64) -> &'static str {
    match op {
        OP_PUSH => "push",
        OP_POP => "pop",
        OP_BULK => "bulk_pop",
        OP_LEN => "len/is_empty",
        OP_EXIT => "exit",
        OP_NONE => "none",
        _ => "unknown",
    }
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed)
    }

    #[inline]
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

#[inline]
fn item_checksum(producer: u32, seq: u64, a: u64, b: u64) -> u64 {
    let mut x = MAGIC ^ (producer as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x ^= seq.rotate_left(17);
    x ^= a.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= b.rotate_left(31);
    let mut z = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[derive(Debug)]
struct Item {
    magic: u64,
    producer: u32,
    seq: u64,
    a: u64,
    b: u64,
    checksum: u64,
}

impl Item {
    #[inline]
    fn new(producer: u32, seq: u64, rng: &mut Rng) -> Self {
        let a = rng.next();
        let b = rng.next();
        let checksum = item_checksum(producer, seq, a, b);
        Item {
            magic: MAGIC,
            producer,
            seq,
            a,
            b,
            checksum,
        }
    }
}

impl Drop for Item {
    fn drop(&mut self) {
        THREAD_DROPS.with(|c| c.set(c.get().wrapping_add(1)));
    }
}

#[derive(Clone, Debug)]
struct Config {
    backend: BackendKind,
    producers: usize,
    consumers: usize,
    observers: usize,
    bulk_percent: u32,
    seed: u64,
    seconds: u64,
    status_interval: u64,
    stall_seconds: u64,
    max_len: usize,
}

fn available_cpus() -> usize {
    thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
}

impl Default for Config {
    fn default() -> Self {
        let cpus = available_cpus();
        Config {
            backend: BackendKind::May,
            producers: 4.min(cpus),
            consumers: 4.min(cpus),
            observers: 0,
            bulk_percent: 0,
            seed: 0x1234_5678_9abc_def0,
            seconds: 60,
            status_interval: 2,
            stall_seconds: 10,
            max_len: 10000,
        }
    }
}

fn usage() -> &'static str {
    "Usage: mpmc_stress [options]\n\
     \n\
     Options:\n\
       --backend NAME       queue backend: may or crossbeam/segqueue (default: may)\n\
       --producers N        producer threads (default: 4, max: available_parallelism)\n\
       --consumers N        consumer threads (default: 4, max: available_parallelism)\n\
       --observers N        len/is_empty observer threads (default: 0, max 16)\n\
       --bulk-percent P     percent of consumer calls that use bulk_pop (0..=100, default 0)\n\
       --seconds S          run duration in seconds; 0 = run until interrupted (default 60)\n\
       --status-interval S  print status every S seconds (default 2)\n\
       --stall-seconds S    warn if producer/consumer progress stalls for S seconds (default 10)\n\
       --max-len N          backpressure: producers wait while queue.len() >= N; 0 = unlimited (default 10000)\n\
       --seed N             RNG seed (default 0x123456789abcdef0)\n\
       --help               show this help\n"
}

fn parse_args() -> Result<Config, String> {
    let mut cfg = Config::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut next = |name: &str| -> Result<String, String> {
            args.next()
                .ok_or_else(|| format!("missing value for {name}"))
        };
        match arg.as_str() {
            "--help" | "-h" => {
                print!("{}", usage());
                std::process::exit(0);
            }
            "--backend" => {
                cfg.backend = match next("--backend")?.as_str() {
                    "may" | "may_queue" => BackendKind::May,
                    "crossbeam" | "segqueue" => BackendKind::SegQueue,
                    other => return Err(format!("invalid --backend: {other}")),
                };
            }
            "--producers" => {
                cfg.producers = next("--producers")?
                    .parse()
                    .map_err(|_| "invalid --producers".to_string())?;
            }
            "--consumers" => {
                cfg.consumers = next("--consumers")?
                    .parse()
                    .map_err(|_| "invalid --consumers".to_string())?;
            }
            "--observers" => {
                cfg.observers = next("--observers")?
                    .parse()
                    .map_err(|_| "invalid --observers".to_string())?;
            }
            "--bulk-percent" => {
                cfg.bulk_percent = next("--bulk-percent")?
                    .parse()
                    .map_err(|_| "invalid --bulk-percent".to_string())?;
            }
            "--seconds" => {
                cfg.seconds = next("--seconds")?
                    .parse()
                    .map_err(|_| "invalid --seconds".to_string())?;
            }
            "--status-interval" => {
                cfg.status_interval = next("--status-interval")?
                    .parse()
                    .map_err(|_| "invalid --status-interval".to_string())?;
            }
            "--stall-seconds" => {
                cfg.stall_seconds = next("--stall-seconds")?
                    .parse()
                    .map_err(|_| "invalid --stall-seconds".to_string())?;
            }
            "--max-len" => {
                cfg.max_len = next("--max-len")?
                    .parse()
                    .map_err(|_| "invalid --max-len".to_string())?;
            }
            "--seed" => {
                let s = next("--seed")?;
                cfg.seed = if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))
                {
                    u64::from_str_radix(hex, 16)
                } else {
                    s.parse()
                }
                .map_err(|_| "invalid --seed".to_string())?;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    let cpus = available_cpus();
    if cfg.producers == 0 || cfg.producers > cpus {
        return Err(format!("--producers must be in 1..={cpus}"));
    }
    if cfg.consumers == 0 || cfg.consumers > cpus {
        return Err(format!("--consumers must be in 1..={cpus}"));
    }
    if cfg.observers > MAX_OBSERVERS {
        return Err(format!("--observers must be <= {MAX_OBSERVERS}"));
    }
    if cfg.bulk_percent > 100 {
        return Err("--bulk-percent must be in 0..=100".to_string());
    }
    if cfg.status_interval == 0 {
        return Err("--status-interval must be >= 1".to_string());
    }
    if cfg.stall_seconds == 0 {
        return Err("--stall-seconds must be >= 1".to_string());
    }
    Ok(cfg)
}

struct WorkerCounters {
    ops: AtomicU64,
    items: AtomicU64,
    bulk_ops: AtomicU64,
    last_ms: AtomicU64,
    last_op: AtomicU64,
    last_producer: AtomicU64,
    last_seq: AtomicU64,
    last_extra: AtomicU64,
}

impl WorkerCounters {
    fn new() -> Self {
        WorkerCounters {
            ops: AtomicU64::new(0),
            items: AtomicU64::new(0),
            bulk_ops: AtomicU64::new(0),
            last_ms: AtomicU64::new(0),
            last_op: AtomicU64::new(OP_NONE),
            last_producer: AtomicU64::new(OP_NONE),
            last_seq: AtomicU64::new(0),
            last_extra: AtomicU64::new(0),
        }
    }
}

struct WorkerStats {
    role: &'static str,
    id: usize,
    counters: CachePadded<WorkerCounters>,
}

impl WorkerStats {
    fn new(role: &'static str, id: usize) -> Self {
        WorkerStats {
            role,
            id,
            counters: CachePadded::new(WorkerCounters::new()),
        }
    }
}

struct Shared {
    queue: Arc<Backend<Item>>,
    stats: Vec<WorkerStats>,
    producers: usize,
    bulk_percent: u32,
    max_len: usize,
    start: Instant,
    stop_producers: AtomicBool,
    producers_done: AtomicBool,
    failed: AtomicBool,
}

impl Shared {
    #[inline]
    fn stopping(&self) -> bool {
        PANICKED.load(Ordering::Relaxed) || self.failed.load(Ordering::Relaxed)
    }
}

struct ProducerResult {
    pushed: u64,
    pushed_sum: u64,
}

struct ConsumerResult {
    items: u64,
    bulk_ops: u64,
    popped_counts: Vec<u64>,
    popped_sums: Vec<u64>,
    drops: u64,
}

fn validate_item(item: &Item, producers: usize, queue: &Backend<Item>) {
    let expected = item_checksum(item.producer, item.seq, item.a, item.b);
    if item.magic != MAGIC || item.producer as usize >= producers || item.checksum != expected {
        let thread = thread::current();
        let name = thread.name().unwrap_or("<unnamed>");
        panic!(
            "MPMC validation failure: thread={name} item={item:?} expected_checksum=0x{expected:016x} \
             queue.len={} queue.is_empty={}",
            queue.len(),
            queue.is_empty()
        );
    }
}

/// Backoff for poll loops: spin briefly, then sleep. Sleeping after the spin
/// budget avoids hammering `len()`: repeated head/tail loads from waiting
/// threads contend with active workers and can dominate the whole run.
#[inline]
fn wait_backoff(streak: usize) {
    if streak < SPIN_LIMIT {
        std::hint::spin_loop();
    } else {
        thread::sleep(SLEEP_BACKOFF);
    }
}

fn producer_worker(shared: Arc<Shared>, idx: usize, producer: usize, seed: u64) -> ProducerResult {
    let counters = &shared.stats[idx].counters;
    let queue = &shared.queue;
    let mut rng = Rng::new(seed ^ 0x1111_1111_1111_1111u64.wrapping_mul(producer as u64 + 1));
    let mut seq = 0u64;
    let mut pushed_sum = 0u64;
    let mut stored_ops = 0u64;

    loop {
        if shared.stopping() || shared.stop_producers.load(Ordering::Relaxed) {
            break;
        }
        counters.last_op.store(OP_PUSH, Ordering::Relaxed);
        counters
            .last_producer
            .store(producer as u64, Ordering::Relaxed);
        counters.last_seq.store(seq, Ordering::Relaxed);

        let item = Item::new(producer as u32, seq, &mut rng);
        let checksum = item.checksum;
        queue.push(item);
        pushed_sum = pushed_sum.wrapping_add(checksum);
        seq += 1;

        // Backpressure: check the length only every LEN_CHECK_INTERVAL pushes
        // and wait for consumers to drain when the queue is at/over the cap.
        if shared.max_len != 0 && seq.is_multiple_of(LEN_CHECK_INTERVAL) {
            let mut wait_streak = 0usize;
            while queue.len() >= shared.max_len {
                if shared.stopping() || shared.stop_producers.load(Ordering::Relaxed) {
                    break;
                }
                wait_backoff(wait_streak);
                wait_streak = wait_streak.saturating_add(1);
            }
        }

        if seq >= stored_ops + 256 {
            stored_ops = seq;
            counters.ops.store(seq, Ordering::Relaxed);
            counters.items.store(seq, Ordering::Relaxed);
            counters
                .last_ms
                .store(shared.start.elapsed().as_millis() as u64, Ordering::Relaxed);
        }
    }

    counters.ops.store(seq, Ordering::Relaxed);
    counters.items.store(seq, Ordering::Relaxed);
    counters
        .last_ms
        .store(shared.start.elapsed().as_millis() as u64, Ordering::Relaxed);
    counters.last_op.store(OP_EXIT, Ordering::Relaxed);
    ProducerResult {
        pushed: seq,
        pushed_sum,
    }
}

fn consumer_worker(shared: Arc<Shared>, idx: usize, consumer: usize, seed: u64) -> ConsumerResult {
    let counters = &shared.stats[idx].counters;
    let queue = &shared.queue;
    let mut rng = Rng::new(seed ^ 0x2222_2222_2222_2222u64.wrapping_mul(consumer as u64 + 1));
    let mut ops = 0u64;
    let mut items = 0u64;
    let mut bulk_ops = 0u64;
    let mut popped_counts = vec![0u64; shared.producers];
    let mut popped_sums = vec![0u64; shared.producers];
    let mut stored_ops = 0u64;
    let mut empty_streak = 0usize;
    let mut done_empty_streak = 0usize;

    loop {
        if shared.stopping() {
            break;
        }
        let use_bulk = (rng.next() % 100) < shared.bulk_percent as u64;
        if use_bulk {
            counters.last_op.store(OP_BULK, Ordering::Relaxed);
            let batch = queue.bulk_pop();
            if batch.is_empty() {
                if shared.producers_done.load(Ordering::Relaxed) {
                    done_empty_streak += 1;
                    if done_empty_streak >= 4 {
                        break;
                    }
                }
                wait_backoff(empty_streak);
                empty_streak = empty_streak.saturating_add(1);
                continue;
            }
            empty_streak = 0;
            done_empty_streak = 0;
            bulk_ops += 1;
            ops += 1;
            let mut last_p = OP_NONE;
            let mut last_s = 0u64;
            let mut last_c = 0u64;
            for item in batch {
                validate_item(&item, shared.producers, queue);
                let p = item.producer as usize;
                popped_counts[p] += 1;
                popped_sums[p] = popped_sums[p].wrapping_add(item.checksum);
                items += 1;
                last_p = p as u64;
                last_s = item.seq;
                last_c = item.checksum;
            }
            counters.last_producer.store(last_p, Ordering::Relaxed);
            counters.last_seq.store(last_s, Ordering::Relaxed);
            counters.last_extra.store(last_c, Ordering::Relaxed);
        } else {
            counters.last_op.store(OP_POP, Ordering::Relaxed);
            match queue.pop() {
                Some(item) => {
                    empty_streak = 0;
                    done_empty_streak = 0;
                    validate_item(&item, shared.producers, queue);
                    let p = item.producer as usize;
                    popped_counts[p] += 1;
                    popped_sums[p] = popped_sums[p].wrapping_add(item.checksum);
                    items += 1;
                    ops += 1;
                    counters.last_producer.store(p as u64, Ordering::Relaxed);
                    counters.last_seq.store(item.seq, Ordering::Relaxed);
                    counters.last_extra.store(item.checksum, Ordering::Relaxed);
                    drop(item);
                }
                None => {
                    if shared.producers_done.load(Ordering::Relaxed) {
                        done_empty_streak += 1;
                        if done_empty_streak >= 4 {
                            break;
                        }
                    }
                    wait_backoff(empty_streak);
                    empty_streak = empty_streak.saturating_add(1);
                    continue;
                }
            }
        }

        if ops >= stored_ops + 256 {
            stored_ops = ops;
            counters.ops.store(ops, Ordering::Relaxed);
            counters.items.store(items, Ordering::Relaxed);
            counters.bulk_ops.store(bulk_ops, Ordering::Relaxed);
            counters
                .last_ms
                .store(shared.start.elapsed().as_millis() as u64, Ordering::Relaxed);
        }
    }

    counters.ops.store(ops, Ordering::Relaxed);
    counters.items.store(items, Ordering::Relaxed);
    counters.bulk_ops.store(bulk_ops, Ordering::Relaxed);
    counters
        .last_ms
        .store(shared.start.elapsed().as_millis() as u64, Ordering::Relaxed);
    counters.last_op.store(OP_EXIT, Ordering::Relaxed);
    let drops = take_thread_drops();
    ConsumerResult {
        items,
        bulk_ops,
        popped_counts,
        popped_sums,
        drops,
    }
}

fn observer_worker(shared: Arc<Shared>, idx: usize, observer: usize, seed: u64) {
    let counters = &shared.stats[idx].counters;
    let queue = &shared.queue;
    let mut rng = Rng::new(seed ^ 0x3333_3333_3333_3333u64.wrapping_mul(observer as u64 + 1));
    let mut ops = 0u64;
    let mut stored_ops = 0u64;

    loop {
        if shared.stopping() || shared.stop_producers.load(Ordering::Relaxed) {
            break;
        }
        counters.last_op.store(OP_LEN, Ordering::Relaxed);
        let len = queue.len();
        let empty = queue.is_empty();
        std::hint::black_box((len, empty));
        ops += 1;

        if ops >= stored_ops + 256 {
            stored_ops = ops;
            counters.ops.store(ops, Ordering::Relaxed);
            counters
                .last_ms
                .store(shared.start.elapsed().as_millis() as u64, Ordering::Relaxed);
        }
        if rng.next() & 0x7ff == 0 {
            thread::yield_now();
        }
    }

    counters.ops.store(ops, Ordering::Relaxed);
    counters
        .last_ms
        .store(shared.start.elapsed().as_millis() as u64, Ordering::Relaxed);
    counters.last_op.store(OP_EXIT, Ordering::Relaxed);
}

#[derive(Default)]
struct Totals {
    ops: u64,
    observer_ops: u64,
    pushes: u64,
    pops: u64,
    bulk_ops: u64,
}

fn collect_totals(stats: &[WorkerStats]) -> Totals {
    let mut totals = Totals::default();
    for worker in stats {
        let c = &worker.counters;
        let ops = c.ops.load(Ordering::Relaxed);
        let items = c.items.load(Ordering::Relaxed);
        match worker.role {
            "producer" => {
                totals.ops = totals.ops.wrapping_add(ops);
                totals.pushes = totals.pushes.wrapping_add(items);
            }
            "consumer" => {
                totals.ops = totals.ops.wrapping_add(ops);
                totals.pops = totals.pops.wrapping_add(items);
                totals.bulk_ops = totals
                    .bulk_ops
                    .wrapping_add(c.bulk_ops.load(Ordering::Relaxed));
            }
            _ => {
                totals.observer_ops = totals.observer_ops.wrapping_add(ops);
            }
        }
    }
    totals
}

fn format_workers(stats: &[WorkerStats], elapsed_ms: u64) -> String {
    let mut out = String::new();
    for worker in stats {
        let c = &worker.counters;
        let last_ms = c.last_ms.load(Ordering::Relaxed);
        let idle_ms = elapsed_ms.saturating_sub(last_ms);
        let last_producer = c.last_producer.load(Ordering::Relaxed);
        let last_producer = if last_producer == OP_NONE {
            "-".to_string()
        } else {
            last_producer.to_string()
        };
        writeln!(
            &mut out,
            "  [{}-{}] ops={} items={} bulk_ops={} idle_ms={} last_op={} last_producer={} last_seq={} last_extra=0x{:016x}",
            worker.role,
            worker.id,
            c.ops.load(Ordering::Relaxed),
            c.items.load(Ordering::Relaxed),
            c.bulk_ops.load(Ordering::Relaxed),
            idle_ms,
            op_name(c.last_op.load(Ordering::Relaxed)),
            last_producer,
            c.last_seq.load(Ordering::Relaxed),
            c.last_extra.load(Ordering::Relaxed),
        )
        .unwrap();
    }
    out
}

fn print_status(shared: &Shared, start: Instant, now: Instant, totals: &Totals) {
    let elapsed = now.duration_since(start);
    let secs = elapsed.as_secs_f64().max(0.001);
    println!(
        "[status] unix={} elapsed={}s ops={} observer_ops={} pushes={} pops={} bulk_ops={} rate={:.0}/s queue.len={} queue.is_empty={}",
        unix_now(),
        elapsed.as_secs(),
        totals.ops,
        totals.observer_ops,
        totals.pushes,
        totals.pops,
        totals.bulk_ops,
        totals.ops as f64 / secs,
        shared.queue.len(),
        shared.queue.is_empty(),
    );
    let _ = std::io::stdout().flush();
}

fn print_stall_report(
    shared: &Shared,
    start: Instant,
    now: Instant,
    stalled_for: Duration,
    totals: &Totals,
) {
    let elapsed = now.duration_since(start);
    eprintln!(
        "[stall] no producer/consumer progress for {}s elapsed={}s ops={} pushes={} pops={} bulk_ops={} queue.len={} queue.is_empty={}",
        stalled_for.as_secs(),
        elapsed.as_secs(),
        totals.ops,
        totals.pushes,
        totals.pops,
        totals.bulk_ops,
        shared.queue.len(),
        shared.queue.is_empty(),
    );
    eprintln!(
        "{}",
        format_workers(&shared.stats, elapsed.as_millis() as u64)
    );
    let _ = std::io::stderr().flush();
}

fn write_failure_report(
    cfg: &Config,
    shared: Option<&Shared>,
    start: Instant,
    failure: &str,
    queue_snapshot: Option<(usize, bool)>,
    backtrace: Option<&str>,
) {
    let elapsed = Instant::now().duration_since(start);
    let (queue_len, queue_empty) = match shared {
        Some(s) => (s.queue.len(), s.queue.is_empty()),
        None => queue_snapshot.unwrap_or((0, false)),
    };
    let totals = shared.map(|s| collect_totals(&s.stats)).unwrap_or_default();

    let mut report = String::new();
    writeln!(&mut report, "===== MPMC STRESS FAILURE =====").unwrap();
    writeln!(
        &mut report,
        "unix={} elapsed={:.3}s pid={} backend={}",
        unix_now(),
        elapsed.as_secs_f64(),
        std::process::id(),
        cfg.backend.name()
    )
    .unwrap();
    writeln!(
        &mut report,
        "config: producers={} consumers={} observers={} bulk_percent={} seed=0x{:016x} seconds={} status_interval={}s stall_seconds={}s max_len={}",
        cfg.producers,
        cfg.consumers,
        cfg.observers,
        cfg.bulk_percent,
        cfg.seed,
        cfg.seconds,
        cfg.status_interval,
        cfg.stall_seconds,
        cfg.max_len
    )
    .unwrap();
    writeln!(
        &mut report,
        "global: ops={} observer_ops={} pushes={} pops={} bulk_ops={} queue.len={} queue.is_empty={}",
        totals.ops,
        totals.observer_ops,
        totals.pushes,
        totals.pops,
        totals.bulk_ops,
        queue_len,
        queue_empty
    )
    .unwrap();
    writeln!(&mut report, "failure: {failure}").unwrap();
    if let Some(shared) = shared {
        writeln!(&mut report, "workers:").unwrap();
        report.push_str(&format_workers(&shared.stats, elapsed.as_millis() as u64));
    }
    if let Some(bt) = backtrace {
        writeln!(&mut report, "backtrace:\n{bt}").unwrap();
    }
    writeln!(&mut report, "===============================").unwrap();

    let path = "mpmc_stress_failure.log";
    match std::fs::write(path, &report) {
        Ok(()) => eprintln!("[failure] report written to {path}"),
        Err(err) => eprintln!("[failure] could not write {path}: {err}"),
    }
    eprintln!("{report}");
    let _ = std::io::stderr().flush();
}

fn install_panic_hook() {
    panic::set_hook(Box::new(|info| {
        let thread = thread::current();
        let name = thread.name().unwrap_or("<unnamed>");
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic payload>".to_string()
        };
        let bt = std::backtrace::Backtrace::force_capture();
        let text = format!("thread '{name}' panicked at {location}: {payload}\nbacktrace:\n{bt}");
        if let Ok(mut slot) = PANIC_INFO.lock() {
            if slot.is_none() {
                *slot = Some(text.clone());
            }
        }
        PANICKED.store(true, Ordering::SeqCst);
        eprintln!("[panic] {text}");
        let _ = std::io::stderr().flush();
    }));
}

fn main() {
    let cfg = match parse_args() {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("error: {err}\n\n{}", usage());
            std::process::exit(2);
        }
    };
    install_panic_hook();

    let start = Instant::now();
    println!(
        "[mpmc_stress] pid={} backend={} producers={} consumers={} observers={} bulk_percent={} seed=0x{:016x} seconds={} status_interval={}s stall_seconds={}s max_len={}",
        std::process::id(),
        cfg.backend.name(),
        cfg.producers,
        cfg.consumers,
        cfg.observers,
        cfg.bulk_percent,
        cfg.seed,
        cfg.seconds,
        cfg.status_interval,
        cfg.stall_seconds,
        cfg.max_len,
    );
    let _ = std::io::stdout().flush();

    let mut stats = Vec::with_capacity(cfg.producers + cfg.consumers + cfg.observers);
    for p in 0..cfg.producers {
        stats.push(WorkerStats::new("producer", p));
    }
    for c in 0..cfg.consumers {
        stats.push(WorkerStats::new("consumer", c));
    }
    for o in 0..cfg.observers {
        stats.push(WorkerStats::new("observer", o));
    }

    let shared = Arc::new(Shared {
        queue: Arc::new(Backend::new(cfg.backend)),
        stats,
        producers: cfg.producers,
        bulk_percent: cfg.bulk_percent,
        max_len: cfg.max_len,
        start,
        stop_producers: AtomicBool::new(false),
        producers_done: AtomicBool::new(false),
        failed: AtomicBool::new(false),
    });

    let seed = cfg.seed;
    let mut producer_handles = Vec::with_capacity(cfg.producers);
    for p in 0..cfg.producers {
        let shared = shared.clone();
        let name = format!("mpmc-producer-{p}");
        let handle = thread::Builder::new()
            .name(name)
            .spawn(move || producer_worker(shared, p, p, seed))
            .expect("failed to spawn producer");
        producer_handles.push(handle);
    }

    let mut consumer_handles = Vec::with_capacity(cfg.consumers);
    for c in 0..cfg.consumers {
        let shared = shared.clone();
        let idx = cfg.producers + c;
        let name = format!("mpmc-consumer-{c}");
        let handle = thread::Builder::new()
            .name(name)
            .spawn(move || consumer_worker(shared, idx, c, seed))
            .expect("failed to spawn consumer");
        consumer_handles.push(handle);
    }

    let mut observer_handles = Vec::with_capacity(cfg.observers);
    for o in 0..cfg.observers {
        let shared = shared.clone();
        let idx = cfg.producers + cfg.consumers + o;
        let name = format!("mpmc-observer-{o}");
        let handle = thread::Builder::new()
            .name(name)
            .spawn(move || observer_worker(shared, idx, o, seed))
            .expect("failed to spawn observer");
        observer_handles.push(handle);
    }

    let status_interval = Duration::from_secs(cfg.status_interval);
    let stall_timeout = Duration::from_secs(cfg.stall_seconds);
    let deadline = if cfg.seconds == 0 {
        None
    } else {
        Some(start + Duration::from_secs(cfg.seconds))
    };
    let mut next_status = start + status_interval;
    let mut last_progress_ops = 0u64;
    let mut last_progress_time = start;
    let mut failure_detected = false;

    loop {
        if PANICKED.load(Ordering::Relaxed) || shared.failed.load(Ordering::Relaxed) {
            failure_detected = true;
            break;
        }
        let now = Instant::now();
        if let Some(deadline) = deadline {
            if now >= deadline {
                break;
            }
        }
        let until_status = next_status.saturating_duration_since(now);
        let until_deadline = deadline
            .map(|d| d.saturating_duration_since(now))
            .unwrap_or(Duration::from_secs(60));
        let sleep_dur = Duration::from_millis(100)
            .min(until_status)
            .min(until_deadline);
        if !sleep_dur.is_zero() {
            thread::sleep(sleep_dur);
        }
        let now = Instant::now();
        if PANICKED.load(Ordering::Relaxed) || shared.failed.load(Ordering::Relaxed) {
            failure_detected = true;
            break;
        }
        if now >= next_status {
            let totals = collect_totals(&shared.stats);
            print_status(&shared, start, now, &totals);
            if totals.ops > last_progress_ops {
                last_progress_ops = totals.ops;
                last_progress_time = now;
            } else {
                let stalled_for = now.duration_since(last_progress_time);
                if stalled_for >= stall_timeout {
                    print_stall_report(&shared, start, now, stalled_for, &totals);
                }
            }
            next_status = now + status_interval;
        }
    }

    if failure_detected {
        shared.failed.store(true, Ordering::Release);
        shared.stop_producers.store(true, Ordering::Release);
        shared.producers_done.store(true, Ordering::Release);
        // Do not join here: if the queue is corrupted a worker may be spinning
        // forever inside a queue operation. Report the live snapshot and exit.
        let panic_info = PANIC_INFO
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .unwrap_or_else(|| "worker panicked or failed".to_string());
        write_failure_report(&cfg, Some(&shared), start, &panic_info, None, None);
        std::process::exit(1);
    }

    // Graceful shutdown: stop producers, drain consumers, stop observers.
    shared.stop_producers.store(true, Ordering::Release);
    let mut producer_results = Vec::with_capacity(cfg.producers);
    let mut join_failed = false;
    for h in producer_handles {
        if PANICKED.load(Ordering::Relaxed) {
            join_failed = true;
            break;
        }
        match h.join() {
            Ok(r) => producer_results.push(r),
            Err(_) => join_failed = true,
        }
    }
    if join_failed || PANICKED.load(Ordering::Relaxed) {
        shared.failed.store(true, Ordering::Release);
        shared.producers_done.store(true, Ordering::Release);
        let panic_info = PANIC_INFO
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .unwrap_or_else(|| "producer thread panicked".to_string());
        write_failure_report(&cfg, Some(&shared), start, &panic_info, None, None);
        std::process::exit(1);
    }

    shared.producers_done.store(true, Ordering::Release);
    let mut consumer_results = Vec::with_capacity(cfg.consumers);
    for h in consumer_handles {
        if PANICKED.load(Ordering::Relaxed) {
            join_failed = true;
            break;
        }
        match h.join() {
            Ok(r) => consumer_results.push(r),
            Err(_) => join_failed = true,
        }
    }
    if !join_failed && !PANICKED.load(Ordering::Relaxed) {
        for h in observer_handles {
            if PANICKED.load(Ordering::Relaxed) {
                join_failed = true;
                break;
            }
            let _ = h.join();
        }
    }
    if join_failed || PANICKED.load(Ordering::Relaxed) {
        let panic_info = PANIC_INFO
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .unwrap_or_else(|| "consumer thread panicked".to_string());
        write_failure_report(&cfg, Some(&shared), start, &panic_info, None, None);
        std::process::exit(1);
    }

    let mut pushed_counts = vec![0u64; cfg.producers];
    let mut pushed_sums = vec![0u64; cfg.producers];
    for (p, result) in producer_results.iter().enumerate() {
        pushed_counts[p] = result.pushed;
        pushed_sums[p] = result.pushed_sum;
    }
    let total_pushed: u64 = pushed_counts.iter().sum();

    let mut popped_counts = vec![0u64; cfg.producers];
    let mut popped_sums = vec![0u64; cfg.producers];
    let mut total_popped = 0u64;
    let mut total_bulk_ops = 0u64;
    let mut total_consumer_drops = 0u64;
    for result in &consumer_results {
        total_popped = total_popped.wrapping_add(result.items);
        total_bulk_ops = total_bulk_ops.wrapping_add(result.bulk_ops);
        total_consumer_drops = total_consumer_drops.wrapping_add(result.drops);
        for p in 0..cfg.producers {
            popped_counts[p] = popped_counts[p].wrapping_add(result.popped_counts[p]);
            popped_sums[p] = popped_sums[p].wrapping_add(result.popped_sums[p]);
        }
    }

    let mut mismatches = Vec::new();
    if total_pushed != total_popped {
        mismatches.push(format!(
            "total push/pop mismatch: pushed={total_pushed} popped={total_popped}"
        ));
    }
    for p in 0..cfg.producers {
        if pushed_counts[p] != popped_counts[p] {
            mismatches.push(format!(
                "producer {p} count mismatch: pushed={} popped={}",
                pushed_counts[p], popped_counts[p]
            ));
        }
        if pushed_sums[p] != popped_sums[p] {
            mismatches.push(format!(
                "producer {p} checksum sum mismatch: pushed_sum=0x{:016x} popped_sum=0x{:016x}",
                pushed_sums[p], popped_sums[p]
            ));
        }
    }

    let queue_snapshot = (shared.queue.len(), shared.queue.is_empty());
    if !mismatches.is_empty() {
        let failure = format!("verification failed: {}", mismatches.join("; "));
        let bt = std::backtrace::Backtrace::force_capture().to_string();
        write_failure_report(
            &cfg,
            Some(&shared),
            start,
            &failure,
            Some(queue_snapshot),
            Some(&bt),
        );
        std::process::exit(1);
    }

    // Drop the queue on the main thread so any remaining items are drained and
    // counted by the thread-local drop counter.
    drop(shared);
    let main_drops = take_thread_drops();
    let total_drops = total_consumer_drops.wrapping_add(main_drops);
    if total_drops != total_pushed {
        let failure = format!(
            "drop accounting mismatch: pushed={total_pushed} dropped={total_drops} \
             consumer_drops={total_consumer_drops} main_drops={main_drops}"
        );
        let bt = std::backtrace::Backtrace::force_capture().to_string();
        write_failure_report(&cfg, None, start, &failure, Some(queue_snapshot), Some(&bt));
        std::process::exit(1);
    }

    let elapsed = Instant::now().duration_since(start);
    let secs = elapsed.as_secs_f64().max(0.001);
    println!(
        "[result] PASS backend={} elapsed={:.3}s pushed={} popped={} bulk_ops={} drops={} rate={:.0}/s leftover_len={} leftover_empty={}",
        cfg.backend.name(),
        elapsed.as_secs_f64(),
        total_pushed,
        total_popped,
        total_bulk_ops,
        total_drops,
        total_pushed as f64 / secs,
        queue_snapshot.0,
        queue_snapshot.1,
    );
    let _ = std::io::stdout().flush();
}
