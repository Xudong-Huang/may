//! Copy a regular file in parallel through `CoIo` on Windows.
//!
//! Each job coroutine owns one source `File` and one destination `File`, and
//! moves one segment of the file. The handles are opened with
//! `FILE_FLAG_OVERLAPPED`; `CoIo` submits their reads and writes as
//! overlapping `ReadFile`/`WriteFile` requests on an I/O completion port, so a
//! job waiting on storage yields instead of blocking its worker thread.
//!
//! Run it with:
//!
//! ```text
//! cargo run --release --example windows_file_copy -- [options] [<src>] [<dst>]
//! ```
//!
//! With no arguments a large temporary source file is generated and copied to
//! a temporary destination, and the copy throughput is printed.
//!
//! Each job opens its own file handles and seeks them to the segment start;
//! `CoIo` reads the initial file position from the handle and tracks the
//! per-request offset in `OVERLAPPED`.

#[cfg(windows)]
#[macro_use]
extern crate may;

#[cfg(windows)]
extern crate docopt;
#[cfg(windows)]
#[macro_use]
extern crate serde_derive;

#[cfg(windows)]
mod example {
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read, Seek, SeekFrom, Write};
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    use docopt::Docopt;
    use may::coroutine;
    use may::io::CoIo;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;

    const VERSION: &str = "0.1.0";

    const USAGE: &str = "
    Copy a regular file in parallel through CoIo on Windows.

    Usage:
      windows_file_copy [-t <threads>] [-j <jobs>] [-c <chunk>] [-s <size>] [<src>] [<dst>]
      windows_file_copy (-h | --help)
      windows_file_copy (-v | --version)

    Options:
      -h --help       Show this screen.
      -v --version    Show version.
      -t <threads>    worker threads [default: 4].
      -j <jobs>       concurrent copy coroutines [default: 8].
      -c <chunk>      bytes per CoIo read in KiB [default: 64].
      -s <size>       size of the generated source file in MiB when <src> is omitted [default: 256].
    ";

    #[derive(Debug, Deserialize)]
    struct Args {
        flag_t: usize,
        flag_j: usize,
        flag_c: usize,
        flag_s: usize,
        flag_v: bool,
        arg_src: Option<String>,
        arg_dst: Option<String>,
    }

    /// Open `path` with `FILE_FLAG_OVERLAPPED` so `CoIo` can register it with
    /// the I/O completion port.
    fn open_overlapped(path: &Path, read: bool, write: bool) -> io::Result<File> {
        OpenOptions::new()
            .read(read)
            .write(write)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .open(path)
    }

    /// Create a file of `size` bytes so the example can run without input.
    fn generate_file(path: &Path, size: u64) -> io::Result<()> {
        let mut file = File::create(path)?;
        let block = vec![0x5au8; 1024 * 1024];
        let mut left = size;
        while left > 0 {
            let n = left.min(block.len() as u64) as usize;
            file.write_all(&block[..n])?;
            left -= n as u64;
        }
        file.sync_all()
    }

    fn copy_segment(
        mut src: CoIo<File>,
        mut dst: CoIo<File>,
        len: u64,
        chunk: usize,
    ) -> io::Result<u64> {
        let mut buf = vec![0u8; chunk];
        let mut copied = 0u64;
        while copied < len {
            let want = (len - copied).min(chunk as u64) as usize;
            let n = src.read(&mut buf[..want])?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "source ended before the segment was copied",
                ));
            }
            dst.write_all(&buf[..n])?;
            copied += n as u64;
        }
        Ok(copied)
    }

    pub fn main() -> io::Result<()> {
        let args: Args = Docopt::new(USAGE)
            .and_then(|d| d.deserialize())
            .unwrap_or_else(|e| e.exit());

        if args.flag_v {
            println!("windows_file_copy: {VERSION}");
            return Ok(());
        }

        may::config().set_workers(args.flag_t.max(1));

        let temp_src = if args.arg_src.is_none() {
            let file = tempfile::Builder::new()
                .prefix("may-win-copy-src-")
                .suffix(".bin")
                .tempfile()?;
            generate_file(file.path(), args.flag_s as u64 * 1024 * 1024)?;
            Some(file)
        } else {
            None
        };
        let src = match &temp_src {
            Some(file) => file.path().to_path_buf(),
            None => PathBuf::from(args.arg_src.as_deref().unwrap()),
        };

        let temp_dst = if args.arg_dst.is_none() {
            Some(
                tempfile::Builder::new()
                    .prefix("may-win-copy-dst-")
                    .suffix(".bin")
                    .tempfile()?,
            )
        } else {
            None
        };
        let dst = match &temp_dst {
            Some(file) => file.path().to_path_buf(),
            None => PathBuf::from(args.arg_dst.as_deref().unwrap()),
        };

        if src == dst {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "source and destination must be different files",
            ));
        }
        let file_len = std::fs::metadata(&src)?.len();

        // Truncate the destination and give it the final size up front. The
        // jobs then write disjoint segments through their own handles.
        File::create(&dst)?.set_len(file_len)?;

        let jobs_count = args.flag_j.max(1);
        let chunk = args.flag_c.max(1) * 1024;
        let segment = file_len.div_ceil(jobs_count as u64);

        let mut jobs = Vec::new();
        for i in 0..jobs_count {
            let start = i as u64 * segment;
            let end = (start + segment).min(file_len);
            if start >= end {
                break;
            }

            let mut src_file = open_overlapped(&src, true, false)?;
            src_file.seek(SeekFrom::Start(start))?;
            let mut dst_file = open_overlapped(&dst, false, true)?;
            dst_file.seek(SeekFrom::Start(start))?;

            jobs.push((CoIo::new(src_file)?, CoIo::new(dst_file)?, end - start));
        }

        println!(
            "copying {} to {} ({} MiB) with {} jobs on {} worker(s), {} KiB per read",
            src.display(),
            dst.display(),
            file_len / (1024 * 1024),
            jobs.len(),
            args.flag_t.max(1),
            args.flag_c.max(1),
        );

        // Start the scheduler (and its I/O completion ports) before the clock
        // starts, so the measurement only covers the copy.
        go!(|| {}).join().unwrap();

        let start = Instant::now();
        let total = coroutine::scope(|scope| {
            let handles: Vec<_> = jobs
                .into_iter()
                .map(|(src, dst, len)| go!(scope, move || copy_segment(src, dst, len, chunk)))
                .collect();

            let mut total = 0u64;
            for handle in handles {
                match handle.join() {
                    Ok(Ok(n)) => total += n,
                    Ok(Err(e)) => eprintln!("job failed: {e}"),
                    Err(_) => eprintln!("job panicked"),
                }
            }
            total
        });
        let elapsed = start.elapsed();

        if total != file_len {
            return Err(io::Error::other(format!(
                "copied {total} bytes, expected {file_len}"
            )));
        }
        let mib = total as f64 / (1024.0 * 1024.0);
        println!(
            "copied {mib:.1} MiB in {:.3}s ({:.1} MiB/s)",
            elapsed.as_secs_f64(),
            mib / elapsed.as_secs_f64(),
        );
        Ok(())
    }
}

#[cfg(windows)]
fn main() {
    if let Err(e) = example::main() {
        eprintln!("windows_file_copy: {e}");
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!(
        "this example requires Windows, for example:\n\
         cargo run --release --example windows_file_copy"
    );
    std::process::exit(2);
}
