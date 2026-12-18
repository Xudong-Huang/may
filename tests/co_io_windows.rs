#![cfg(windows)]

//! Windows `CoIo` regular-file tests.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

use may::io::CoIo;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;

fn open_overlapped(path: &Path, read: bool, write: bool, create: bool) -> File {
    OpenOptions::new()
        .read(read)
        .write(write)
        .create(create)
        .truncate(create)
        .custom_flags(FILE_FLAG_OVERLAPPED)
        .open(path)
        .unwrap()
}

fn run_in_coroutine<F, T>(f: F) -> T
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let handle = unsafe { may::coroutine::Builder::new().spawn(f) }.unwrap();
    handle.join().unwrap()
}

#[test]
fn co_io_regular_file_requires_overlapped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync.bin");
    std::fs::write(&path, b"regular").unwrap();

    // A handle opened without FILE_FLAG_OVERLAPPED is rejected up front instead
    // of failing later when it is associated with the completion port.
    let file = std::fs::File::open(&path).unwrap();
    let err: std::io::Error = match CoIo::new(file) {
        Ok(_) => panic!("non-overlapped file handle must be rejected"),
        Err(e) => e.into(),
    };
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(err.to_string().contains("FILE_FLAG_OVERLAPPED"));
}

#[test]
fn co_io_regular_file_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("read.bin");
    let data = b"regular file read through overlapped CoIo";
    std::fs::write(&path, data).unwrap();

    let path2 = path.clone();
    run_in_coroutine(move || {
        let mut io = CoIo::new(open_overlapped(&path2, true, false, false)).unwrap();

        let mut buf = [0u8; 7];
        io.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"regular");

        let mut rest = Vec::new();
        io.read_to_end(&mut rest).unwrap();
        assert_eq!(&rest[..], &data[7..]);

        // Reading at the end of file is a zero-byte read.
        assert_eq!(io.read(&mut buf).unwrap(), 0);
    });
}

#[test]
fn co_io_regular_file_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("write.bin");

    let path2 = path.clone();
    run_in_coroutine(move || {
        let mut io = CoIo::new(open_overlapped(&path2, false, true, true)).unwrap();
        io.write_all(b"written ").unwrap();
        io.write_all(b"through CoIo").unwrap();
        io.flush().unwrap();
    });

    assert_eq!(std::fs::read(&path).unwrap(), b"written through CoIo");
}

#[test]
fn co_io_regular_file_offset() {
    let dir = tempfile::tempdir().unwrap();
    let read_path = dir.path().join("read.bin");
    let write_path = dir.path().join("write.bin");
    std::fs::write(&read_path, b"0123456789abcdef").unwrap();

    let read_path2 = read_path.clone();
    let write_path2 = write_path.clone();
    run_in_coroutine(move || {
        // The initial offset comes from the handle's current file pointer.
        let mut file = open_overlapped(&read_path2, true, true, false);
        file.seek(SeekFrom::Start(10)).unwrap();
        let mut io = CoIo::new(file).unwrap();

        // Sequential reads advance the tracked offset.
        let mut buf = [0u8; 2];
        io.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ab");

        // Writes and reads share the sequential offset.
        io.write_all(b"XY").unwrap();
        io.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ef");

        // Reading at the end of file returns 0 rather than ERROR_HANDLE_EOF.
        assert_eq!(io.read(&mut buf).unwrap(), 0);

        // `into_inner` syncs the handle's file pointer to the final position.
        let mut file = io.into_inner();
        assert_eq!(file.stream_position().unwrap(), 16);

        // Writes also advance the offset across calls.
        let file = open_overlapped(&write_path2, true, true, true);
        let mut io = CoIo::new(file).unwrap();
        io.write_all(b"hello").unwrap();
        io.write_all(b" world").unwrap();
        drop(io);

        // Both words of the 64-bit offset must reach the OVERLAPPED offset:
        // at 4 GiB this file is past EOF, while a zero high word would read
        // from the start instead.
        let mut file = open_overlapped(&read_path2, true, false, false);
        file.seek(SeekFrom::Start(0x1_0000_0000)).unwrap();
        let mut io = CoIo::new(file).unwrap();
        assert_eq!(io.read(&mut buf).unwrap(), 0);
    });

    assert_eq!(std::fs::read(&read_path).unwrap(), b"0123456789abXYef");
    assert_eq!(std::fs::read(&write_path).unwrap(), b"hello world");
}

#[test]
fn co_io_parallel_file_copy() {
    const SIZE: usize = 1024 * 1024;
    const JOBS: usize = 8;
    const CHUNK: usize = 16 * 1024;

    let dir = tempfile::tempdir().unwrap();
    let src_path = dir.path().join("parallel_src.bin");
    let dst_path = dir.path().join("parallel_dst.bin");
    let data: Vec<u8> = (0..SIZE).map(|i| (i % 251) as u8).collect();
    std::fs::write(&src_path, &data).unwrap();
    std::fs::write(&dst_path, vec![0u8; SIZE]).unwrap();

    let src_path2 = src_path.clone();
    let dst_path2 = dst_path.clone();
    run_in_coroutine(move || {
        let segment = SIZE.div_ceil(JOBS);
        let mut handles = Vec::new();
        for i in 0..JOBS {
            let start = i * segment;
            let end = (start + segment).min(SIZE);
            if start >= end {
                break;
            }
            let src = src_path2.clone();
            let dst = dst_path2.clone();
            let handle = unsafe {
                may::coroutine::Builder::new().spawn(move || -> std::io::Result<()> {
                    let mut src_file = open_overlapped(&src, true, false, false);
                    src_file.seek(SeekFrom::Start(start as u64)).unwrap();
                    let mut src = CoIo::new(src_file).unwrap();

                    let mut dst_file = open_overlapped(&dst, false, true, false);
                    dst_file.seek(SeekFrom::Start(start as u64)).unwrap();
                    let mut dst = CoIo::new(dst_file).unwrap();

                    let mut buf = vec![0u8; CHUNK];
                    let mut copied = 0usize;
                    let len = end - start;
                    while copied < len {
                        let want = (len - copied).min(CHUNK);
                        let n = src.read(&mut buf[..want])?;
                        if n == 0 {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::UnexpectedEof,
                                "source ended before the segment was copied",
                            ));
                        }
                        dst.write_all(&buf[..n])?;
                        copied += n;
                    }
                    Ok(())
                })
            }
            .unwrap();
            handles.push(handle);
        }
        for handle in handles {
            handle.join().unwrap().unwrap();
        }
    });

    assert_eq!(std::fs::read(&dst_path).unwrap(), data);
}
