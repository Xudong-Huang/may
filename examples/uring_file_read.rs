//! Read a regular file in parallel through `CoIo` on the io_uring backend.
//!
//! Each reader coroutine owns its own `File` and `CoIo` and reads one segment
//! of the file. For regular files `CoIo` always submits `IORING_OP_READ` to
//! the ring (the non-blocking fast path is only used for sockets and pipes),
//! so a reader waiting on storage yields its worker thread instead of
//! blocking it. Several readers can therefore keep several device requests in
//! flight at the same time.
//!
//! Run it with:
//!
//! ```text
//! cargo run --release --features io_uring --example uring_file_read -- [options] [path]
//! ```
//!
//! Without a path, a temporary file is generated so the example is
//! self-contained. Generated data is served from the page cache, so pass a
//! real (preferably cold) file to measure storage throughput.

#[cfg(all(target_os = "linux", feature = "io_uring"))]
#[macro_use]
extern crate may;

#[cfg(all(target_os = "linux", feature = "io_uring"))]
extern crate docopt;
#[cfg(all(target_os = "linux", feature = "io_uring"))]
#[macro_use]
extern crate serde_derive;

#[cfg(all(target_os = "linux", feature = "io_uring"))]
mod example {
    use std::fs::File;
    use std::io::{self, Read, Seek, SeekFrom, Write};
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    use docopt::Docopt;
    use may::coroutine;
    use may::io::CoIo;

    const VERSION: &str = "0.1.0";

    const USAGE: &str = "
    Read a regular file in parallel through CoIo on the io_uring backend.

    Usage:
      uring_file_read [-t <threads>] [-j <readers>] [-c <chunk>] [-s <size>] [<path>]
      uring_file_read (-h | --help)
      uring_file_read (-v | --version)

    Options:
      -h --help       Show this screen.
      -v --version    Show version.
      -t <threads>    worker threads [default: 4].
      -j <readers>    concurrent reader coroutines [default: 16].
      -c <chunk>      bytes per io_uring read in KiB [default: 64].
      -s <size>       size of the generated file in MiB when <path> is omitted [default: 256].
    ";

    #[derive(Debug, Deserialize)]
    struct Args {
        flag_t: usize,
        flag_j: usize,
        flag_c: usize,
        flag_s: usize,
        flag_v: bool,
        arg_path: Option<String>,
    }

    /// Create a file of `size` bytes so the example can run without input.
    fn generate_file(path: &Path, size: u64) -> io::Result<()> {
        let mut file = File::create(path)?;
        let block = vec![0x5au8; 1024 * 1024];
        // Keep the total an exact multiple of the block length by sizing down
        // the final write; the content itself is not meaningful.
        let mut left = size;
        while left > 0 {
            let n = left.min(block.len() as u64) as usize;
            file.write_all(&block[..n])?;
            left -= n as u64;
        }
        file.sync_all()
    }

    /// Read `len` bytes from `io`, which was created over a file positioned at
    /// the start of the segment.
    fn read_segment(mut io: CoIo<File>, len: u64, chunk: usize) -> io::Result<u64> {
        let mut buf = vec![0u8; chunk];
        let mut read = 0u64;
        while read < len {
            let want = (len - read).min(chunk as u64) as usize;
            let n = io.read(&mut buf[..want])?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "file ended before the segment was read",
                ));
            }
            read += n as u64;
        }
        Ok(read)
    }

    pub fn main() -> io::Result<()> {
        let args: Args = Docopt::new(USAGE)
            .and_then(|d| d.deserialize())
            .unwrap_or_else(|e| e.exit());

        if args.flag_v {
            println!("uring_file_read: {VERSION}");
            return Ok(());
        }

        may::config().set_workers(args.flag_t.max(1));

        let temp_file = if args.arg_path.is_none() {
            let file = tempfile::Builder::new()
                .prefix("may-uring-read-")
                .suffix(".bin")
                .tempfile()?;
            generate_file(file.path(), args.flag_s as u64 * 1024 * 1024)?;
            Some(file)
        } else {
            None
        };
        let path = match &temp_file {
            Some(file) => file.path().to_path_buf(),
            None => PathBuf::from(args.arg_path.as_deref().unwrap()),
        };

        let file_len = std::fs::metadata(&path)?.len();
        let readers = args.flag_j.max(1);
        let chunk = args.flag_c.max(1) * 1024;
        let segment = file_len.div_ceil(readers as u64);

        // Open one independent file description per reader and seek it to the
        // segment start. Each description has its own file position, so the
        // ring's `IORING_OP_READ` with offset -1 reads the right region.
        let mut jobs = Vec::new();
        for i in 0..readers {
            let start = i as u64 * segment;
            let end = (start + segment).min(file_len);
            if start >= end {
                break;
            }

            let mut file = File::open(&path)?;
            file.seek(SeekFrom::Start(start))?;
            jobs.push((CoIo::new(file)?, end - start));
        }

        println!(
            "reading {} ({} MiB) with {} readers on {} worker(s), {} KiB per read",
            path.display(),
            file_len / (1024 * 1024),
            jobs.len(),
            args.flag_t.max(1),
            args.flag_c.max(1),
        );

        // Start the scheduler (and its io_uring rings) before the clock starts,
        // so the measurement only covers the file reads.
        go!(|| {}).join().unwrap();

        let start = Instant::now();
        let total = coroutine::scope(|scope| {
            let handles: Vec<_> = jobs
                .into_iter()
                .map(|(io, len)| go!(scope, move || read_segment(io, len, chunk)))
                .collect();

            let mut total = 0u64;
            for handle in handles {
                match handle.join() {
                    Ok(Ok(n)) => total += n,
                    Ok(Err(e)) => eprintln!("reader failed: {e}"),
                    Err(_) => eprintln!("reader panicked"),
                }
            }
            total
        });
        let elapsed = start.elapsed();

        if total != file_len {
            return Err(io::Error::other(format!(
                "read {total} bytes, expected {file_len}"
            )));
        }
        let mib = total as f64 / (1024.0 * 1024.0);
        println!(
            "read {mib:.1} MiB in {:.3}s ({:.1} MiB/s)",
            elapsed.as_secs_f64(),
            mib / elapsed.as_secs_f64(),
        );
        Ok(())
    }
}

#[cfg(all(target_os = "linux", feature = "io_uring"))]
fn main() {
    if let Err(e) = example::main() {
        eprintln!("uring_file_read: {e}");
        std::process::exit(1);
    }
}

#[cfg(not(all(target_os = "linux", feature = "io_uring")))]
fn main() {
    eprintln!(
        "this example requires Linux and the io_uring feature, for example:\n\
         cargo run --release --features io_uring --example uring_file_read"
    );
    std::process::exit(2);
}
