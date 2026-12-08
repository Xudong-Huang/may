use std::thread;
use std::time::{Duration, Instant};
extern crate generator;
#[macro_use]
extern crate may;

use crate::coroutine::yield_now;
use generator::Gn;
use may::coroutine;

#[test]
fn panic_coroutine() {
    let j: coroutine::JoinHandle<()> = go!(move || {
        panic!("panic inside coroutine");
    });
    match j.join() {
        Ok(_) => panic!("test should return panic"),
        Err(panic) => match panic.downcast_ref::<&str>() {
            Some(e) => println!("Panicked inside: {e:?}"),
            None => panic!("panic type wrong"),
        },
    }
}

#[test]
fn cancel_coroutine() {
    let j = go!(move || {
        // suspend the coroutine to simulate an endless loop
        println!("before cancel");
        coroutine::park();
        println!("canceled, should not come here");
        // next 'sys call would cause a Cancel panic'
        coroutine::sleep(Duration::from_secs(1000000));
    });

    // let the coroutine run
    thread::sleep(Duration::from_millis(10));

    unsafe { j.coroutine().cancel() };

    match j.join() {
        Ok(_) => panic!("test should return panic"),
        Err(panic) => {
            use generator::Error;
            match panic.downcast_ref::<Error>() {
                Some(&Error::Cancel) => println!("coroutine cancelled"),
                _ => panic!("panic type wrong"),
            }
        }
    }
}

#[test]
fn join_handle_is_finished() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let done = Arc::new(AtomicBool::new(false));
    let d = done.clone();
    let j = go!(move || {
        while !d.load(Ordering::SeqCst) {
            yield_now();
        }
        42
    });

    // the coroutine cannot finish until `done` is set
    assert!(!j.is_finished());
    done.store(true, Ordering::SeqCst);

    while !j.is_finished() {
        yield_now();
    }
    // a finished handle can still be joined and yields the result
    assert_eq!(j.join().unwrap(), 42);
}

#[test]
#[cfg(feature = "io_cancel")]
fn cancel_io_coroutine() {
    let j = go!(move || {
        let listener = may::net::TcpListener::bind(("0.0.0.0", 1234)).unwrap();
        println!("listening on {:?}", listener.local_addr().unwrap());

        for stream in listener.incoming() {
            match stream {
                Ok(_s) => println!("got a connection"),
                Err(e) => println!("err = {e:?}"),
            }
        }
    });

    // let the coroutine run
    thread::sleep(Duration::from_millis(10));

    unsafe { j.coroutine().cancel() };

    match j.join() {
        Ok(_) => panic!("test should return panic"),
        Err(panic) => {
            use generator::Error;
            match panic.downcast_ref::<Error>() {
                Some(&Error::Cancel) => println!("coroutine cancelled"),
                _ => panic!("panic type wrong"),
            }
        }
    }
}

// A coroutine blocked in `WaitIo::wait_io` must unwind on cancel. This is the
// regression test for the `RawIoBlock::yield_back` override that used to clear
// the cancel bit instead of re-checking it, leaving `join()` hanging forever.
#[test]
#[cfg(all(unix, feature = "io_cancel"))]
fn cancel_wait_io_coroutine() {
    use may::io::WaitIo;
    use std::sync::mpsc::channel;

    let (tx, rx) = channel();

    let j = go!(move || {
        // a listening socket has no io event until a connection arrives, so
        // `wait_io()` suspends the coroutine until a cancel resumes it
        let listener = may::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        tx.send(()).unwrap();
        listener.wait_io()
    });

    // wait until the coroutine is blocked in wait_io
    rx.recv().unwrap();

    unsafe { j.coroutine().cancel() };

    match j.join() {
        Ok(_) => panic!("test should return panic"),
        Err(panic) => {
            use generator::Error;
            match panic.downcast_ref::<Error>() {
                Some(&Error::Cancel) => println!("coroutine cancelled"),
                _ => panic!("panic type wrong"),
            }
        }
    }
}

#[test]
fn one_coroutine() {
    let j = go!(move || {
        println!("hello, coroutine");
    });
    j.join().unwrap();
}

#[test]
fn coroutine_result() {
    let j = go!(move || {
        println!("hello, coroutine");
        100
    });

    assert_eq!(j.join().unwrap(), 100);
}

// the result is too large to fit an atomic word and is not `Sync`, so the
// result packet takes the boxed fallback
#[test]
fn coroutine_result_non_sync_and_large() {
    use std::cell::Cell;

    let j = go!(move || Cell::new([1u64, 2u64]));
    let result = j.join().unwrap();
    assert_eq!(result.get(), [1, 2]);
}

#[test]
fn multi_coroutine() {
    for i in 0..10 {
        go!(move || {
            println!("hi, coroutine{i}");
        });
    }
    thread::sleep(Duration::from_millis(200));
}

#[test]
fn test_yield() {
    let j = go!(move || {
        println!("hello, coroutine");
        yield_now();
        println!("goodbye, coroutine");
    });
    j.join().unwrap();
}

#[test]
fn multi_yield() {
    for i in 0..10 {
        go!(move || {
            println!("hi, coroutine{i}");
            yield_now();
            println!("bye, coroutine{i}");
        });
    }
    thread::sleep(Duration::from_millis(200));
}

#[test]
fn spawn_inside() {
    go!(coroutine::Builder::new().name("parent".to_owned()), || {
        let me = coroutine::current();
        println!("hi, I'm parent: {me:?}");
        for i in 0..10 {
            go!(move || {
                println!("hi, I'm child{i:?}");
                yield_now();
                println!("bye from child{i:?}");
            });
        }
        yield_now();
        println!("bye from parent: {me:?}");
    })
    .unwrap()
    .join()
    .unwrap();

    thread::sleep(Duration::from_millis(200));
}

#[test]
fn wait_join() {
    let j = go!(move || {
        println!("hi, I'm parent");
        let join = (0..10)
            .map(|i| {
                go!(move || {
                    println!("hi, I'm child{i}");
                    yield_now();
                    println!("bye from child{i}");
                })
            })
            .collect::<Vec<_>>();

        for j in join {
            j.join().unwrap();
        }
        println!("bye from parent");
    });
    j.join().unwrap();
}

#[test]
fn scoped_coroutine() {
    let mut array = [1, 2, 3];
    coroutine::scope(|scope| {
        for i in &mut array {
            go!(scope, move || {
                *i += 1;
            });
        }
    });

    assert_eq!(array[0], 2);
    assert_eq!(array[1], 3);
    assert_eq!(array[2], 4);
}

#[test]
fn scope_returns_value() {
    let value = coroutine::scope(|_scope| 42);
    assert_eq!(value, 42);
}

#[test]
fn scoped_handle_join_returns_result() {
    let mut x = 0;
    let value = coroutine::scope(|scope| {
        let handle = scope.spawn(|| {
            x += 1;
            x * 2
        });
        handle.join().unwrap()
    });

    assert_eq!(value, 2);
    assert_eq!(x, 1);
}

#[test]
fn scoped_handle_join_returns_panic() {
    let had_panic = coroutine::scope(|scope| {
        let handle = scope.spawn(|| -> () { panic!("scoped panic") });
        handle.join().is_err()
    });

    assert!(had_panic);
}

#[test]
#[should_panic(expected = "scoped panic")]
fn scoped_unjoined_panic_propagates() {
    coroutine::scope(|scope| {
        scope.spawn(|| -> () { panic!("scoped panic") });
    });
}

#[test]
fn scoped_nested_spawn() {
    let mut x = 0;
    coroutine::scope(|scope| {
        scope.spawn(|| {
            scope.spawn(|| {
                x += 1;
            });
        });
    });

    assert_eq!(x, 1);
}

#[test]
fn scoped_defer_runs_lifo() {
    use std::sync::Mutex;

    let order = Mutex::new(Vec::new());
    coroutine::scope(|scope| {
        scope.defer(|| order.lock().unwrap().push(1));
        scope.defer(|| order.lock().unwrap().push(2));
    });

    assert_eq!(*order.lock().unwrap(), vec![2, 1]);
}

#[test]
fn scoped_panicking_defer_still_joins() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let child_done = Arc::new(AtomicBool::new(false));
    let c = child_done.clone();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        coroutine::scope(|scope| {
            scope.spawn(move || {
                coroutine::sleep(Duration::from_millis(10));
                c.store(true, Ordering::SeqCst);
            });
            // this dtor runs before the auto-join of the coroutine above
            scope.defer(|| panic!("defer panic"));
        })
    }));

    assert!(result.is_err());
    assert!(child_done.load(Ordering::SeqCst));
}

#[test]
fn scoped_body_panic_still_joins() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let child_done = Arc::new(AtomicBool::new(false));
    let c = child_done.clone();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        coroutine::scope(|scope| -> () {
            scope.spawn(move || {
                coroutine::sleep(Duration::from_millis(10));
                c.store(true, Ordering::SeqCst);
            });
            panic!("body panic");
        })
    }));

    assert!(result.is_err());
    assert!(child_done.load(Ordering::SeqCst));
}

#[test]
fn scoped_handle_is_finished() {
    coroutine::scope(|scope| {
        let handle = scope.spawn(|| ());
        while !handle.is_finished() {
            yield_now();
        }
        assert!(handle.join().is_ok());
    });
}

#[test]
fn scoped_builder_spawn() {
    let value = coroutine::scope(|scope| {
        coroutine::Builder::new()
            .stack_size(0x20_000)
            .spawn_scoped(scope, || 21)
            .unwrap()
            .join()
            .unwrap()
    });

    assert_eq!(value, 21);
}

#[test]
fn scoped_builder_spawn_invalid_id() {
    coroutine::scope(|scope| {
        let result = coroutine::Builder::new()
            .id(usize::MAX)
            .spawn_scoped(scope, || ());
        assert!(result.is_err());
    });
}

#[test]
fn yield_from_gen() {
    let mut a = 0;
    coroutine::scope(|scope| {
        go!(scope, || {
            let g = Gn::<()>::new_scoped(|mut scope| {
                while a < 10 {
                    unsafe { scope.yield_unsafe(a) };
                    // this is yield from the generator context!
                    yield_now();
                    a += 1;
                }
                a
            });
            g.fold((), |_, i| {
                println!("got {i}");
            });
        });
    });

    assert_eq!(a, 10);
}

#[test]
fn unpark() {
    let mut a = 0;
    let mut b = 0;
    let (first_park_tx, first_park_rx) = std::sync::mpsc::channel();
    coroutine::scope(|scope| {
        let h = go!(scope, || {
            let co = coroutine::current();
            println!("child coroutine name:{co:?}");
            co.unpark();
            a = 5;
            b += a;
            coroutine::park();
            a = 10;
            b += a;
            // Report that the child's own unpark token has been consumed.
            // The parent must not unpark before this point: park tokens
            // coalesce, so an early parent unpark would merge with the
            // child's own token, the first `park` would consume both, and
            // the second `park` would wait forever. The old fixed sleep
            // only narrowed that window; it hung whenever the child was
            // not scheduled within 100ms (seen on the windows-latest
            // release test job).
            first_park_tx.send(()).unwrap();
            coroutine::park();
        });

        first_park_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("child did not consume its own unpark token");
        h.coroutine().unpark();
    });

    assert_eq!(a, 10);
    assert_eq!(b, 15);
}

#[test]
fn park_timeout() {
    let mut a = 0;
    coroutine::scope(|scope| {
        let h = go!(scope, || {
            let co = coroutine::current();
            co.unpark();
            a = 5;
            coroutine::park_timeout(Duration::from_millis(100));
            let now = Instant::now();
            coroutine::park_timeout(Duration::from_millis(10));
            assert!(now.elapsed() >= Duration::from_millis(10));
            // let now = Instant::now();
            coroutine::park_timeout(Duration::from_millis(100));
            // this test may fail if the scheduler is a little bit slow
            // assert!(now.elapsed() < Duration::from_millis(100));
            assert_eq!(a, 5);
            a = 10;
        });

        thread::sleep(Duration::from_millis(50));
        h.coroutine().unpark();
    });

    assert_eq!(a, 10);
}

#[test]
fn test_sleep() {
    let now = Instant::now();
    coroutine::sleep(Duration::from_millis(500));
    assert!(now.elapsed() >= Duration::from_millis(500));

    coroutine::scope(|scope| {
        for _ in 0..1000 {
            go!(scope, || {
                let now = Instant::now();
                coroutine::sleep(Duration::from_millis(100));
                assert!(now.elapsed() >= Duration::from_millis(100));
            });
        }
    });
}

#[test]
fn join_macro() {
    use may::sync::mpsc::channel;

    let (tx1, rx1) = channel();
    let (tx2, rx2) = channel();

    go!(move || {
        tx2.send("hello").unwrap();
        coroutine::sleep(Duration::from_millis(100));
        tx1.send(42).unwrap();
    });

    join!(
        coroutine::sleep(Duration::from_millis(1000)),
        {
            // `Receiver` is `!Sync`, so move it into the scoped coroutine
            // instead of borrowing it.
            let rx1 = rx1;
            let x = rx1.recv().unwrap();
            assert_eq!(x, 42);
            assert!(rx1.try_recv().is_err());
        },
        {
            let rx2 = rx2;
            let a = rx2.recv().unwrap();
            assert_eq!(a, "hello");
            assert!(rx2.try_recv().is_err());
        }
    );
}

#[test]
fn go_with_macro() {
    use may::sync::mpsc::channel;

    let (tx1, rx1) = channel();
    let (tx2, rx2) = channel();

    go_with!(8192, move || {
        tx1.send(coroutine::current().stack_size()).unwrap();
    })
    .unwrap()
    .join()
    .unwrap();

    go_with!("test_task", 10240, move || {
        let task = coroutine::current();
        let msg = (task.name().map(ToOwned::to_owned), task.stack_size());
        tx2.send(msg).unwrap();
    })
    .unwrap()
    .join()
    .unwrap();

    {
        let x = rx1.recv().unwrap();
        assert_eq!(x, 8192);
    }
    {
        let (name, stack_size) = rx2.recv().unwrap();
        assert_eq!(name, Some("test_task".to_owned()));
        assert_eq!(stack_size, 10240);
    }
}
