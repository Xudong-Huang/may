//! A coroutine that overflows its stack must end the process.
//!
//! The overflow is fatal by design (`stack overflow detected`, exit code 1),
//! but it used to be detected only from the stack usage sample, which most
//! overflows do not disturb: the process then kept running with a coroutine
//! whose stack was abandoned without running any destructor.
//!
//! `Config::set_stack_overflow_hook` replaces the exit with a function of the
//! program's own.
//!
//! The overflow happens in a child process: this test binary run again with
//! `MAY_TEST_STACK_OVERFLOW_CHILD` set.
#![cfg(unix)]

use std::process::Command;

const CHILD_ENV: &str = "MAY_TEST_STACK_OVERFLOW_CHILD";

/// Recurse until the stack is exhausted. Each frame is larger than a page
/// and written once, so it is the compiler's stack probe that reaches the
/// guard page and the bottom of the stack is left untouched.
#[inline(never)]
#[allow(unconditional_recursion)]
fn recurse(depth: u64) -> u64 {
    let mut frame = std::mem::MaybeUninit::<[u8; 6000]>::uninit();
    let first = frame.as_mut_ptr().cast::<u8>();
    unsafe { first.write_volatile(depth as u8) };
    let below = std::hint::black_box(recurse(depth + 1));
    below + u64::from(unsafe { first.read_volatile() })
}

fn exiting_hook(co: &may::coroutine::Coroutine) {
    println!("hook called for {:?}", co.name());
    std::process::exit(70);
}

fn returning_hook(co: &may::coroutine::Coroutine) {
    println!("hook called for {:?}", co.name());
}

/// Does nothing unless run as the child of one of the tests below.
#[test]
fn overflowing_child() {
    let Some(mode) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    match mode.to_str() {
        Some("exiting_hook") => {
            may::config().set_stack_overflow_hook(exiting_hook);
        }
        Some("returning_hook") => {
            may::config().set_stack_overflow_hook(returning_hook);
        }
        _ => {}
    }
    let builder = may::coroutine::Builder::new().name("overflower".to_owned());
    let handle = may::go!(builder, || recurse(0)).unwrap();
    let overflowed = handle.join().is_err();
    // The join is released just before the process exits, so this line may
    // or may not be printed; the exit code is what tells the outcomes apart.
    println!("child survived, join reported an error: {overflowed}");
    // give a worker thread that is about to end the process the time to do
    // so before this test, and with it the child, finishes normally
    std::thread::sleep(std::time::Duration::from_millis(500));
}

fn run_child(mode: &str) -> std::process::Output {
    Command::new(std::env::current_exe().unwrap())
        .args([
            "overflowing_child",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_ENV, mode)
        .output()
        .unwrap()
}

#[test]
fn stack_overflow_ends_the_process() {
    let output = run_child("default");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "child should exit with code 1\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stderr.contains("stack overflow detected"),
        "child should report the overflow\nstdout: {stdout}\nstderr: {stderr}"
    );
}

#[test]
fn stack_overflow_hook_replaces_the_exit() {
    let output = run_child("exiting_hook");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(70),
        "the hook's exit code should be the child's\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("hook called for Some(\"overflower\")"),
        "the hook should get the overflowed coroutine\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stderr.contains("stack overflow detected"),
        "stderr: {stderr}"
    );
}

#[test]
fn process_continues_when_the_stack_overflow_hook_returns() {
    let output = run_child("returning_hook");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "child should finish normally\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("hook called for Some(\"overflower\")"),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("child survived, join reported an error: true"),
        "stdout: {stdout}\nstderr: {stderr}"
    );
}
