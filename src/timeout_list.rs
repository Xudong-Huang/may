use std::cmp;
use std::collections::{BinaryHeap, HashMap};
use std::mem;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use may_queue::mpsc::Queue;
use may_queue::mpsc_list_v1::{self, Entry, Receiver, Sender};
use parking_lot::{Mutex, RwLock};

use crate::timer_parker::Parker;

const HASH_CAP: usize = 1024;

#[inline]
fn get_instant() -> &'static Instant {
    static START_TIME: OnceLock<Instant> = OnceLock::new();
    START_TIME.get_or_init(Instant::now)
}
// get the current wall clock in ns
#[inline]
pub fn now() -> u64 {
    // we need a Monotonic Clock here
    get_instant().elapsed().as_nanos().min(u64::MAX as u128) as u64
}

#[inline]
fn timeout_deadline(now: u64, dur: Duration) -> (u64, u64) {
    let interval = dur.as_nanos().min(u64::MAX.saturating_sub(now) as u128) as u64;
    (interval, now + interval)
}

// timeout event data
pub struct TimeoutData<T> {
    time: u64,   // the wall clock in ns that the timer expires
    pub data: T, // the data associate with the timeout event
}

// timeout handler which can be removed/cancelled
pub type TimeoutHandle<T> = Entry<TimeoutData<T>>;

struct TimeoutQueueWrapper<T> {
    sender: Sender<TimeoutData<T>>,
    // the receiver is `!Sync`, the wrapper itself is shared between the
    // producers and the consuming timer thread, so serializing access keeps
    // the single-consumer invariant
    receiver: Mutex<Receiver<TimeoutData<T>>>,
    in_use: AtomicUsize,
}

impl<T> TimeoutQueueWrapper<T> {
    fn new() -> Self {
        let (sender, receiver) = mpsc_list_v1::channel();
        TimeoutQueueWrapper {
            sender,
            receiver: Mutex::new(receiver),
            in_use: AtomicUsize::new(0),
        }
    }
}

type IntervalList<T> = Arc<TimeoutQueueWrapper<T>>;

// the lists are shared between the producers and the consuming timer thread
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<TimeoutQueueWrapper<()>>();
};

// this is the data type that used by the binary heap to get the latest timer
struct IntervalEntry<T> {
    time: u64,             // the head timeout value in the list, should be latest
    list: IntervalList<T>, // point to the interval list
    interval: u64,
}

impl<T> IntervalEntry<T> {
    // trigger the timeout event with the supplying function
    // return next expire time
    pub fn pop_timeout<F>(&self, now: u64, f: &F) -> Option<u64>
    where
        F: Fn(T),
    {
        let p = |v: &TimeoutData<T>| v.time <= now;
        // do not hold the receiver lock while running the timeout handler
        loop {
            let timeout = self.list.receiver.lock().pop_if(&p);
            match timeout {
                Some(timeout) => f(timeout.data),
                None => break,
            }
        }
        self.list.receiver.lock().peek_with(|t| t.time)
    }
}

impl<T> PartialEq for IntervalEntry<T> {
    fn eq(&self, other: &Self) -> bool {
        self.time == other.time
    }
}

impl<T> Eq for IntervalEntry<T> {}

impl<T> PartialOrd for IntervalEntry<T> {
    fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> cmp::Ord for IntervalEntry<T> {
    fn cmp(&self, other: &Self) -> cmp::Ordering {
        other.time.cmp(&self.time)
    }
}

// the timeout list data structure
pub struct TimeOutList<T> {
    // interval based hash map, protected by rw lock
    interval_map: RwLock<HashMap<u64, IntervalList<T>>>,
    // a priority queue, each element is the head of a mpsc queue
    timer_bh: Mutex<BinaryHeap<IntervalEntry<T>>>,
}

impl<T> TimeOutList<T> {
    pub fn new() -> Self {
        TimeOutList {
            interval_map: RwLock::new(HashMap::with_capacity(HASH_CAP)),
            timer_bh: Mutex::new(BinaryHeap::new()),
        }
    }

    fn install_timer_bh(&self, entry: IntervalEntry<T>) {
        if entry.list.in_use.fetch_add(1, Ordering::AcqRel) == 0 {
            self.timer_bh.lock().push(entry);
        }
    }

    // add a timeout event to the list
    // this can be called in any thread
    // return the handle, whether the new node became the head of its interval
    // list (only then may the selector's next wake need updating), and the
    // absolute expiration time of the node
    pub fn add_timer(&self, dur: Duration, data: T) -> (TimeoutHandle<T>, bool, u64) {
        let (interval, time) = timeout_deadline(now(), dur);
        //println!("add timer = {:?}", time);

        let timeout = TimeoutData { time, data };

        let interval_list = {
            // use the read lock protect
            let interval_map_r = self.interval_map.read();
            (*interval_map_r).get(&interval).cloned()
            // drop the read lock here
        };

        if let Some(interval_list) = interval_list {
            let (handle, is_head) = interval_list.sender.push(timeout);
            if is_head {
                // install the interval list to the binary heap
                self.install_timer_bh(IntervalEntry {
                    time,
                    interval,
                    list: interval_list,
                });
            }
            return (handle, is_head, time);
        }

        // if the interval list is not there, get the write locker to install the list
        // use the write lock protect
        let mut interval_map_w = self.interval_map.write();
        // recheck the interval list in case other thread may install it
        if let Some(interval_list) = (*interval_map_w).get(&interval) {
            let (handle, is_head) = interval_list.sender.push(timeout);
            if is_head {
                // this rarely happens
                self.install_timer_bh(IntervalEntry {
                    time,
                    interval,
                    list: interval_list.clone(),
                });
            }
            return (handle, is_head, time);
        }

        let interval_list = Arc::new(TimeoutQueueWrapper::<T>::new());
        let ret = interval_list.sender.push(timeout).0;
        (*interval_map_w).insert(interval, interval_list.clone());
        // drop the write lock here
        mem::drop(interval_map_w);

        // install the new interval list to the binary heap
        self.install_timer_bh(IntervalEntry {
            time,
            interval,
            list: interval_list,
        });

        (ret, true, time)
    }

    // schedule in the timer thread
    // this will remove all the expired timeout event
    // and call the supplied function with registered data
    // return the time in ns for the next expiration
    pub fn schedule_timer<F: Fn(T)>(&self, now: u64, f: &F) -> Option<u64> {
        loop {
            // first peek the BH to see if there is any timeout event
            let mut entry = {
                let mut timer_bh = self.timer_bh.lock();
                let top_entry = timer_bh.peek()?;

                // the latest timeout event not happened yet
                if top_entry.time > now {
                    return Some(top_entry.time - now);
                }

                // find out one entry
                let entry = timer_bh.pop().unwrap();
                entry.list.in_use.store(0, Ordering::Release);
                entry
            };

            // consume all the timeout event
            // the binary heap can be modified here
            // during running the timeout handler
            match entry.pop_timeout(now, f) {
                Some(time) => {
                    if entry.list.in_use.fetch_add(1, Ordering::AcqRel) == 0 {
                        // re-push the entry
                        entry.time = time;
                        self.timer_bh.lock().push(entry);
                    }
                }

                None => {
                    // if the interval list is empty, need to delete it
                    let mut interval_map_w = self.interval_map.write();
                    // recheck the list, other thread may append data to it.
                    // nodes removed by a handle stay linked until the consumer
                    // retires them, so skip those tombstones here
                    let next_time = entry.list.receiver.lock().peek_with(|t| t.time);
                    match next_time {
                        Some(time) => {
                            if entry.list.in_use.fetch_add(1, Ordering::AcqRel) == 0 {
                                // release the w lock first, we don't need it any more
                                mem::drop(interval_map_w);
                                entry.time = time;
                                self.timer_bh.lock().push(entry);
                            }
                        }
                        None => {
                            // if the len of the hash map is big enough just leave the queue there
                            if (*interval_map_w).len() > HASH_CAP {
                                // the list is really empty now, we can safely remove it
                                (*interval_map_w).remove(&entry.interval);
                            }
                        }
                    }
                }
            }
        }
    }
}

pub struct TimerThread<T> {
    timer_list: TimeOutList<T>,
    // collect the remove request
    remove_list: Queue<TimeoutHandle<T>>,
    // the timer thread wakeup handler
    parker: Parker,
}

impl<T> TimerThread<T> {
    pub fn new() -> Self {
        TimerThread {
            timer_list: TimeOutList::new(),
            remove_list: Queue::new(),
            parker: Parker::new(),
        }
    }

    pub fn add_timer(&self, dur: Duration, data: T) -> TimeoutHandle<T> {
        let (h, is_recal, _) = self.timer_list.add_timer(dur, data);
        // wake up the timer thread if it's a new queue
        if is_recal {
            self.parker.notify();
        }
        h
    }

    pub fn del_timer(&self, handle: TimeoutHandle<T>) {
        self.remove_list.push(handle);
        self.parker.notify();
    }

    // the timer thread function
    pub fn run<F: Fn(T)>(&self, f: &F) {
        let current_thread = Arc::new(thread::current());
        loop {
            // SAFETY: the timer thread is the only consumer of `remove_list`.
            while let Some(h) = unsafe { self.remove_list.pop() } {
                h.remove();
            }
            // We must register the thread handle first or there will be no
            // signal to wake up the timer thread. A producer that queued work
            // before the registration found the slot empty and could not
            // wake us, so re-check for queued removals and wake ourselves.
            self.parker.arm(&current_thread);
            if !self.remove_list.is_empty() {
                self.parker.notify();
            }

            match self.timer_list.schedule_timer(now(), f) {
                Some(time) => self.parker.park(Some(Duration::from_nanos(time))),
                None => self.parker.park(None),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_deadline_saturates_for_unrepresentable_durations() {
        assert_eq!(
            timeout_deadline(10, Duration::from_nanos(u64::MAX)),
            (u64::MAX - 10, u64::MAX)
        );
        assert_eq!(
            timeout_deadline(10, Duration::MAX),
            (u64::MAX - 10, u64::MAX)
        );
        assert_eq!(timeout_deadline(10, Duration::from_nanos(5)), (5, 15));
        assert_eq!(
            timeout_deadline(u64::MAX, Duration::from_secs(1)),
            (0, u64::MAX)
        );
    }

    #[test]
    fn test_timeout_list() {
        let timer = Arc::new(TimerThread::<usize>::new());
        let t = timer.clone();
        let f = |data: usize| {
            println!("timeout data:{data:?}");
        };
        thread::spawn(move || t.run(&f));
        let t1 = timer.clone();
        thread::spawn(move || {
            t1.add_timer(Duration::from_millis(1000), 50);
            t1.add_timer(Duration::from_millis(1000), 60);
            t1.add_timer(Duration::from_millis(1400), 70);
        });
        thread::sleep(Duration::from_millis(10));
        timer.add_timer(Duration::from_millis(1000), 10);
        timer.add_timer(Duration::from_millis(500), 40);
        timer.add_timer(Duration::from_millis(1200), 20);
        thread::sleep(Duration::from_millis(100));
        timer.add_timer(Duration::from_millis(1000), 30);

        thread::sleep(Duration::from_millis(1500));
    }
}
