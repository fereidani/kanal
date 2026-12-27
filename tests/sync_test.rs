// Not compiled under loom: these tests use real threads, real time and
// tokio; the loom models live in tests/loom.rs.
#![cfg(not(loom))]

mod utils;
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

use kanal::{
    bounded, bounded_lazy, unbounded, ReceiveError, Receiver, SendError,
    SendTimeoutError, Sender,
};
use utils::*;

fn new<T>(cap: Option<usize>) -> (Sender<T>, Receiver<T>) {
    match cap {
        None => unbounded(),
        Some(cap) => bounded(cap),
    }
}

fn delay() {
    std::thread::sleep(Duration::from_millis(10));
}

fn mpmc(cap: Option<usize>) {
    let (tx, rx) = new(cap);

    crossbeam::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|_| {
                for _i in 0..MESSAGES / THREADS {
                    tx.send(Box::new(1)).unwrap();
                }
            });
        }

        for _ in 0..THREADS {
            scope.spawn(|_| {
                for _ in 0..MESSAGES / THREADS {
                    assert_eq!(rx.recv().unwrap(), Box::new(1));
                }
            });
        }
    })
    .unwrap();
}

macro_rules! mpmc_dyn {
    ($new:expr,$cap:expr) => {
        let (tx, rx) = new($cap);

        crossbeam::scope(|scope| {
            for _ in 0..THREADS {
                scope.spawn(|_| {
                    for _i in 0..MESSAGES / THREADS {
                        tx.send($new).unwrap();
                    }
                });
            }

            for _ in 0..THREADS {
                scope.spawn(|_| {
                    for _ in 0..MESSAGES / THREADS {
                        rx.recv().unwrap();
                    }
                });
            }
        })
        .unwrap();
    };
}

macro_rules! integrity_test {
    ($zero:expr,$ones:expr) => {
        let (tx, rx) = new(Some(0));
        crossbeam::scope(|scope| {
            scope.spawn(|_| {
                for _ in 0..MESSAGES {
                    tx.send($zero).unwrap();
                    tx.send($ones).unwrap();
                }
            });
            for _ in 0..MESSAGES {
                assert_eq!(rx.recv().unwrap(), $zero);
                assert_eq!(rx.recv().unwrap(), $ones);
            }
        })
        .unwrap();
        let (tx, rx) = new(Some(1));
        crossbeam::scope(|scope| {
            scope.spawn(|_| {
                for _ in 0..MESSAGES {
                    tx.send($zero).unwrap();
                    tx.send($ones).unwrap();
                }
            });
            for _ in 0..MESSAGES {
                assert_eq!(rx.recv().unwrap(), $zero);
                assert_eq!(rx.recv().unwrap(), $ones);
            }
        })
        .unwrap();
        let (tx, rx) = new(None);
        crossbeam::scope(|scope| {
            scope.spawn(|_| {
                for _ in 0..MESSAGES {
                    tx.send($zero).unwrap();
                    tx.send($ones).unwrap();
                }
            });
            for _ in 0..MESSAGES {
                assert_eq!(rx.recv().unwrap(), $zero);
                assert_eq!(rx.recv().unwrap(), $ones);
            }
        })
        .unwrap();
    };
}

fn mpsc(cap: Option<usize>) {
    let (tx, rx) = new(cap);

    crossbeam::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|_| {
                for _i in 0..MESSAGES / THREADS {
                    tx.send(Box::new(1)).unwrap();
                }
            });
        }

        for _ in 0..MESSAGES {
            assert_eq!(rx.recv().unwrap(), Box::new(1));
        }
    })
    .unwrap();
}

fn seq(cap: Option<usize>) {
    let (tx, rx) = new(cap);

    for _i in 0..MESSAGES {
        tx.send(Box::new(1)).unwrap();
    }

    for _ in 0..MESSAGES {
        assert_eq!(rx.recv().unwrap(), Box::new(1));
    }
}

fn spsc(cap: Option<usize>) {
    let (tx, rx) = new(cap);

    crossbeam::scope(|scope| {
        scope.spawn(|_| {
            for _i in 0..MESSAGES {
                tx.send(Box::new(1)).unwrap();
            }
        });

        for _ in 0..MESSAGES {
            assert_eq!(rx.recv().unwrap(), Box::new(1));
        }
    })
    .unwrap();
}

#[test]
fn spsc_delayed_receive() {
    let (tx, rx) = new(0.into());
    crossbeam::scope(|scope| {
        scope.spawn(|_| {
            for _i in 0..10 {
                tx.send(Box::new(1)).unwrap();
            }
        });

        for _ in 0..10 {
            delay();
            assert_eq!(rx.recv().unwrap(), Box::new(1));
        }
    })
    .unwrap();
}

#[test]
fn spsc_delayed_send() {
    let (tx, rx) = new(0.into());
    crossbeam::scope(|scope| {
        scope.spawn(|_| {
            for _i in 0..10 {
                delay();
                tx.send(Box::new(1)).unwrap();
            }
        });

        for _ in 0..10 {
            assert_eq!(rx.recv().unwrap(), Box::new(1));
        }
    })
    .unwrap();
}

#[test]
fn spsc_overaligned_zst() {
    #[repr(align(1024))]
    struct Foo;

    let (tx, rx) = new(0.into());
    crossbeam::scope(|scope| {
        scope.spawn(|_| {
            for _i in 0..10 {
                delay();
                tx.send(Foo).unwrap();
            }
        });

        for _ in 0..10 {
            rx.recv().unwrap();
        }
    })
    .unwrap();
}

#[test]
fn integrity_u8() {
    integrity_test!(0u8, !0u8);
}

#[test]
fn integrity_u16() {
    integrity_test!(0u16, !0u16);
}

#[test]
fn integrity_u32() {
    integrity_test!(0u32, !0u32);
}

#[test]
fn integrity_u64() {
    integrity_test!(0u64, !0u64);
}

#[test]
fn integrity_box_u64() {
    integrity_test!(Box::new(0u64), Box::new(!0u64));
}

#[test]
fn integrity_big() {
    integrity_test!((0u64, 0u64, 0u64, 0u64), (!0u64, !0u64, !0u64, !0u64));
}

#[test]
fn integrity_string() {
    integrity_test!("", "not empty");
}

#[test]
fn integrity_big_tail() {
    integrity_test!((0u64, 0u64, 0u64, 0u8), (!0u64, !0u64, !0u64, !0u8));
}

#[test]
fn integrity_padded_rust() {
    integrity_test!(
        Padded {
            a: false,
            b: 0x0,
            c: 0x0
        },
        Padded {
            a: true,
            b: 0xFF,
            c: 0xFFFFFFFF
        }
    );
}

#[test]
fn integrity_padded_c() {
    integrity_test!(
        PaddedReprC {
            a: false,
            b: 0x0,
            c: 0x0
        },
        PaddedReprC {
            a: true,
            b: 0xFF,
            c: 0xFFFFFFFF
        }
    );
}

#[test]
fn single_message() {
    let (tx, rx) = new(Some(1));
    tx.send(Box::new(1)).unwrap();
    assert_eq!(rx.recv().unwrap(), Box::new(1));
}

// Channel logic tests
#[test]
fn recv_from_half_closed_queue() {
    let (tx, rx) = new(Some(1));
    tx.send(Box::new(1)).unwrap();
    drop(tx);
    // it's ok to receive data from queue of half closed channel
    assert_eq!(rx.recv().unwrap(), Box::new(1));
}

#[test]
fn drain_into_test() {
    const TEST_LENGTH: usize = 1000;
    let (tx, rx) = new(Some(TEST_LENGTH));
    for i in 0..TEST_LENGTH {
        tx.send(Box::new(i)).unwrap();
    }
    let mut vec = Vec::new();
    assert_eq!(rx.drain_into(&mut vec).unwrap(), TEST_LENGTH);
    assert_eq!(vec.len(), TEST_LENGTH);
    for (i, v) in vec.iter().enumerate() {
        assert_eq!(**v, i);
    }
}

#[test]
fn drain_into_test_zero_sized() {
    const TEST_LENGTH: usize = 100;
    let (tx, rx) = new(None);
    for _ in 0..TEST_LENGTH {
        let tx = tx.clone();
        thread::spawn(move || {
            tx.send(0xff).unwrap();
        });
    }
    std::thread::sleep(Duration::from_millis(1000));
    let mut vec = Vec::new();
    assert_eq!(rx.drain_into(&mut vec).unwrap(), TEST_LENGTH);
    assert_eq!(vec.len(), TEST_LENGTH);
    for v in vec.iter() {
        assert_eq!(*v, 0xff);
    }
}

#[test]
fn drain_into_blocking_returns_available_immediately() {
    const TEST_LENGTH: usize = 1000;
    let (tx, rx) = new(Some(TEST_LENGTH));
    for i in 0..TEST_LENGTH {
        tx.send(Box::new(i)).unwrap();
    }
    let mut vec = Vec::new();
    assert_eq!(rx.drain_into_blocking(&mut vec).unwrap(), TEST_LENGTH);
    for (i, v) in vec.iter().enumerate() {
        assert_eq!(**v, i);
    }
}

#[test]
fn drain_into_blocking_waits_for_first_message() {
    const TEST_LENGTH: usize = 100;
    let (tx, rx) = new(Some(4));
    let t = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        for i in 0..TEST_LENGTH {
            tx.send(Box::new(i)).unwrap();
        }
    });
    let mut vec = Vec::new();
    while vec.len() < TEST_LENGTH {
        assert!(rx.drain_into_blocking(&mut vec).unwrap() >= 1);
    }
    for (i, v) in vec.iter().enumerate() {
        assert_eq!(**v, i);
    }
    t.join().unwrap();
}

#[test]
fn drain_into_blocking_rendezvous() {
    const TEST_LENGTH: usize = 100;
    let (tx, rx) = new(Some(0));
    let t = thread::spawn(move || {
        for i in 0..TEST_LENGTH {
            tx.send(Box::new(i)).unwrap();
        }
    });
    let mut vec = Vec::new();
    while vec.len() < TEST_LENGTH {
        assert!(rx.drain_into_blocking(&mut vec).unwrap() >= 1);
    }
    for (i, v) in vec.iter().enumerate() {
        assert_eq!(**v, i);
    }
    t.join().unwrap();
}

#[test]
fn drain_into_blocking_terminated_errors() {
    let (tx, rx) = new(Some(2));
    tx.send(Box::new(0)).unwrap();
    drop(tx);
    let mut vec = Vec::new();
    // queued data is still drained after the sender is gone
    assert_eq!(rx.drain_into_blocking(&mut vec).unwrap(), 1);
    // now the channel is terminated
    assert!(rx.drain_into_blocking(&mut vec).is_err());
}

#[test]
fn recv_from_half_closed_channel() {
    let (tx, rx) = new::<u64>(Some(1));
    drop(tx);
    assert_eq!(rx.recv().err().unwrap(), ReceiveError());
}

#[test]
fn recv_from_closed_channel() {
    let (tx, rx) = new::<u64>(Some(1));
    tx.close().unwrap();
    assert_eq!(rx.recv().err().unwrap(), ReceiveError());
}

#[test]
fn recv_from_closed_channel_queue() {
    let (tx, rx) = new(Some(1));
    tx.send(Box::new(1)).unwrap();
    tx.close().unwrap();
    // it's not possible to read data from queue of fully closed channel
    assert_eq!(rx.recv().err().unwrap(), ReceiveError());
}

#[test]
fn send_to_half_closed_channel() {
    let (tx, rx) = new(Some(1));
    drop(rx);
    assert!(matches!(tx.send(Box::new(1)).err().unwrap(), SendError(_)));
}

#[test]
fn send_to_closed_channel() {
    let (tx, rx) = new(Some(1));
    rx.close().unwrap();
    assert!(matches!(tx.send(Box::new(1)).err().unwrap(), SendError(_)));
}

// Channel drop tests
#[test]
fn drop_test() {
    let counter = Arc::new(AtomicUsize::new(0));
    mpmc_dyn!(DropTester::new(counter.clone(), 10), Some(1));
    assert_eq!(counter.load(Ordering::SeqCst), MESSAGES);
}

#[test]
fn drop_test_in_queue() {
    let counter = Arc::new(AtomicUsize::new(0));
    let (s, r) = new(Some(10));
    for _ in 0..10 {
        s.send(DropTester::new(counter.clone(), 1234)).unwrap();
    }
    r.close().unwrap();
    assert_eq!(counter.load(Ordering::SeqCst), 10_usize);
}

#[test]
fn drop_test_send_to_closed() {
    let counter = Arc::new(AtomicUsize::new(0));
    let (s, r) = new(Some(10));
    r.close().unwrap();
    for _ in 0..10 {
        // will fail
        let _ = s.send(DropTester::new(counter.clone(), 1234));
    }
    assert_eq!(counter.load(Ordering::SeqCst), 10_usize);
}

#[test]
fn drop_test_send_to_half_closed() {
    let counter = Arc::new(AtomicUsize::new(0));
    let (s, r) = new(Some(10));
    drop(r);
    for _ in 0..10 {
        // will fail
        let _ = s.send(DropTester::new(counter.clone(), 1234));
    }
    assert_eq!(counter.load(Ordering::SeqCst), 10_usize);
}

#[test]
fn drop_test_in_signal() {
    let (s, r) = new(Some(0));

    crossbeam::scope(|scope| {
        let counter = Arc::new(AtomicUsize::new(0));
        let mut list = Vec::new();
        for _ in 0..10 {
            let counter = counter.clone();
            let s = s.clone();
            let t = scope.spawn(move |_| {
                let _ = s.send(DropTester::new(counter.clone(), 1234));
            });
            list.push(t);
        }
        std::thread::sleep(Duration::from_millis(1000));
        r.close().unwrap();
        for t in list {
            t.join().unwrap();
        }
        assert_eq!(counter.load(Ordering::SeqCst), 10_usize);
    })
    .unwrap();
}

#[test]
fn vec_test() {
    mpmc_dyn!(vec![1, 2, 3], Some(1));
}

#[test]
fn seq_n() {
    seq(Some(MESSAGES));
}

#[test]
fn seq_u() {
    seq(None);
}

#[test]
fn spsc_1() {
    spsc(Some(1));
}
#[test]
fn spsc_0() {
    spsc(Some(0));
}
#[test]
fn spsc_n() {
    spsc(Some(MESSAGES));
}
#[test]
fn spsc_u() {
    spsc(None);
}

#[test]
fn mpsc_1() {
    mpsc(Some(1));
}
#[test]
fn mpsc_0() {
    mpsc(Some(0));
}
#[test]
fn mpsc_n() {
    mpsc(Some(MESSAGES));
}
#[test]
fn mpsc_u() {
    mpsc(None);
}

#[test]
fn mpmc_1() {
    mpmc(Some(1));
}
#[test]
fn mpmc_0() {
    mpmc(Some(0));
}
#[test]
fn mpmc_n() {
    mpmc(Some(MESSAGES));
}
#[test]
fn mpmc_u() {
    mpmc(None);
}

fn send_many(channel_size: Option<usize>) {
    let (s, r) = new(channel_size);
    std::thread::spawn(move || {
        let mut msgs: std::collections::VecDeque<usize> =
            (0..MESSAGES).collect();
        s.send_many(&mut msgs).unwrap();
    });

    for i in 0..MESSAGES {
        assert_eq!(r.recv().unwrap(), i);
    }
}

#[test]
fn send_many_0() {
    send_many(Some(0));
}

#[test]
fn send_many_1() {
    send_many(Some(1));
}

#[test]
fn send_many_u() {
    send_many(None);
}

// Lazily allocated bounded channel tests

#[test]
fn bounded_lazy_enforces_upper_bound() {
    let (s, r) = bounded_lazy::<usize>(1, 8);
    assert!(s.is_bounded());
    assert_eq!(s.capacity(), 8);
    assert_eq!(r.capacity(), 8);
    // the queue grows from its single initial slot up to the upper bound
    for i in 0..8 {
        assert!(!s.is_full());
        s.try_send(i).unwrap();
    }
    assert!(s.is_full());
    assert_eq!(s.len(), 8);
    // and says no at the upper bound, giving the message back
    assert_eq!(s.try_send(8), Err(SendTimeoutError::Timeout(8)));
    assert_eq!(s.try_send_realtime(8), Err(SendTimeoutError::Timeout(8)));
    assert_eq!(
        s.send_timeout(8, Duration::from_millis(10)),
        Err(SendTimeoutError::Timeout(8))
    );
    assert_eq!(s.len(), 8);
    for i in 0..8 {
        assert_eq!(r.recv().unwrap(), i);
    }
    assert_eq!(r.try_recv().unwrap(), None);
    // room is available again after the queue is drained
    s.try_send(8).unwrap();
    assert_eq!(r.recv().unwrap(), 8);
}

#[test]
fn bounded_lazy_without_initial_slots() {
    let (s, r) = bounded_lazy::<usize>(0, 100);
    for i in 0..100 {
        s.try_send(i).unwrap();
    }
    assert!(s.try_send(100).unwrap_err().is_timeout());
    for i in 0..100 {
        assert_eq!(r.recv().unwrap(), i);
    }
}

#[test]
fn bounded_lazy_initial_above_max_is_lowered() {
    let (s, r) = bounded_lazy::<usize>(100, 2);
    assert_eq!(s.capacity(), 2);
    s.try_send(1).unwrap();
    s.try_send(2).unwrap();
    assert!(s.try_send(3).unwrap_err().is_timeout());
    assert_eq!(r.recv().unwrap(), 1);
    assert_eq!(r.recv().unwrap(), 2);
}

#[test]
fn bounded_lazy_zero_max_is_rendezvous() {
    let (s, r) = bounded_lazy::<usize>(16, 0);
    assert_eq!(s.capacity(), 0);
    assert!(s.is_full());
    // nothing is ever queued without a receiver
    assert!(s.try_send(1).unwrap_err().is_timeout());
    assert_eq!(s.len(), 0);
    let t = thread::spawn(move || {
        for i in 0..100 {
            s.send(i).unwrap();
        }
    });
    for i in 0..100 {
        assert_eq!(r.recv().unwrap(), i);
    }
    t.join().unwrap();
}

#[test]
fn bounded_lazy_unlimited_max_is_unbounded() {
    let (s, r) = bounded_lazy::<usize>(0, usize::MAX);
    assert!(!s.is_bounded());
    for i in 0..1000 {
        s.send(i).unwrap();
    }
    for i in 0..1000 {
        assert_eq!(r.recv().unwrap(), i);
    }
}

/// The queue grows while its content wraps around the end of the buffer;
/// the order of the messages must survive every growth step.
#[test]
fn bounded_lazy_keeps_order_while_growing_wrapped_queue() {
    let (s, r) = bounded_lazy::<usize>(3, 1000);
    let mut next_send = 0;
    let mut next_recv = 0;
    // each round sends three messages and receives two, so the backlog
    // keeps growing with the queue head moving through the buffer
    while next_send < 1500 {
        for _ in 0..3 {
            s.send(next_send).unwrap();
            next_send += 1;
        }
        for _ in 0..2 {
            assert_eq!(r.recv().unwrap(), next_recv);
            next_recv += 1;
        }
    }
    assert_eq!(r.len(), next_send - next_recv);
    while next_recv < next_send {
        assert_eq!(r.recv().unwrap(), next_recv);
        next_recv += 1;
    }
}

/// A sender that reached the upper bound waits in the waitlist and its
/// message must be taken in order once the receiver makes room.
#[test]
fn bounded_lazy_sender_waits_at_upper_bound() {
    let (s, r) = bounded_lazy::<usize>(0, 4);
    for i in 0..4 {
        s.send(i).unwrap();
    }
    let t = thread::spawn(move || {
        // the queue is full, this send has to wait for the receiver
        s.send(4).unwrap();
        s.send(5).unwrap();
    });
    delay();
    assert_eq!(r.len(), 4);
    for i in 0..6 {
        assert_eq!(r.recv().unwrap(), i);
    }
    t.join().unwrap();
    assert_eq!(r.recv(), Err(ReceiveError()));
}

#[test]
fn bounded_lazy_send_many_and_drain_into() {
    let (s, r) = bounded_lazy::<usize>(2, 100);
    let mut msgs: std::collections::VecDeque<usize> = (0..150).collect();
    let t = thread::spawn(move || {
        // fills the queue up to the upper bound in one step and waits
        // with the rest
        s.send_many(&mut msgs).unwrap();
        assert!(msgs.is_empty());
    });
    let mut received = Vec::new();
    while received.len() < 150 {
        r.drain_into_blocking(&mut received).unwrap();
    }
    assert_eq!(received, (0..150).collect::<Vec<_>>());
    t.join().unwrap();
}

#[test]
fn bounded_lazy_drop_test_in_queue() {
    let counter = Arc::new(AtomicUsize::new(0));
    let (s, r) = bounded_lazy(1, 100);
    for _ in 0..100 {
        s.send(DropTester::new(counter.clone(), 1234)).unwrap();
    }
    assert_eq!(counter.load(Ordering::SeqCst), 0);
    r.close().unwrap();
    assert_eq!(counter.load(Ordering::SeqCst), 100_usize);
}

#[test]
fn seq_lazy() {
    let (tx, rx) = bounded_lazy(0, MESSAGES);

    for _i in 0..MESSAGES {
        tx.send(Box::new(1)).unwrap();
    }

    for _ in 0..MESSAGES {
        assert_eq!(rx.recv().unwrap(), Box::new(1));
    }
}

#[test]
fn spsc_lazy() {
    let (tx, rx) = bounded_lazy(0, 1024);

    crossbeam::scope(|scope| {
        scope.spawn(|_| {
            for i in 0..MESSAGES {
                tx.send(Box::new(i)).unwrap();
            }
        });

        for i in 0..MESSAGES {
            assert_eq!(rx.recv().unwrap(), Box::new(i));
        }
    })
    .unwrap();
}

#[test]
fn mpmc_lazy() {
    let (tx, rx) = bounded_lazy(1, 64);

    crossbeam::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|_| {
                for _i in 0..MESSAGES / THREADS {
                    tx.send(Box::new(1)).unwrap();
                }
            });
        }

        for _ in 0..THREADS {
            scope.spawn(|_| {
                for _ in 0..MESSAGES / THREADS {
                    assert_eq!(rx.recv().unwrap(), Box::new(1));
                }
            });
        }
    })
    .unwrap();
}

#[test]
fn clear_discards_queue_and_blocked_senders() {
    struct Counted(Arc<AtomicUsize>);
    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let drops = Arc::new(AtomicUsize::new(0));
    let (s, r) = bounded(2);
    s.send(Counted(drops.clone())).unwrap();
    s.send(Counted(drops.clone())).unwrap();
    let handles: Vec<_> = (0..3)
        .map(|_| {
            let s = s.clone();
            let drops = drops.clone();
            thread::spawn(move || s.send(Counted(drops)))
        })
        .collect();
    thread::sleep(Duration::from_millis(200));
    r.clear().unwrap();
    // The blocked sends complete as if their messages were received
    for h in handles {
        assert!(h.join().unwrap().is_ok());
    }
    assert_eq!(drops.load(Ordering::SeqCst), 5);
    assert_eq!(r.len(), 0);
    // The channel stays open
    s.send(Counted(drops.clone())).unwrap();
    drop(r.recv().unwrap());
    assert_eq!(drops.load(Ordering::SeqCst), 6);
}

#[test]
fn clear_completes_rendezvous_senders() {
    let (s, r) = bounded::<usize>(0);
    let handles: Vec<_> = (0..4)
        .map(|i| {
            let s = s.clone();
            thread::spawn(move || s.send(i))
        })
        .collect();
    thread::sleep(Duration::from_millis(200));
    r.clear().unwrap();
    for h in handles {
        h.join().unwrap().unwrap();
    }
    assert_eq!(r.try_recv().unwrap(), None);
}

#[test]
fn clear_keeps_waiting_receivers() {
    let (s, r) = bounded::<usize>(0);
    let r2 = r.clone();
    let h = thread::spawn(move || r2.recv().unwrap());
    thread::sleep(Duration::from_millis(100));
    r.clear().unwrap();
    s.send(7).unwrap();
    assert_eq!(h.join().unwrap(), 7);
}

#[test]
fn clear_on_closed_and_disconnected_channels() {
    // Messages of dropped senders are still discarded
    let (s, r) = bounded(4);
    s.send(1).unwrap();
    drop(s);
    r.clear().unwrap();
    assert_eq!(r.recv(), Err(ReceiveError()));

    let (s, r) = bounded(4);
    s.send(1).unwrap();
    r.close().unwrap();
    assert_eq!(r.clear(), Err(ReceiveError()));

    // The send side clears the channel while a receiver is alive
    let (s, r) = bounded(4);
    s.send(1).unwrap();
    s.clear().unwrap();
    assert_eq!(r.len(), 0);
    drop(r);
    assert_eq!(s.clear(), Err(ReceiveError()));
}

#[test]
fn clear_keeps_capacity_limits() {
    let (s, r) = bounded_lazy::<usize>(2, 5);
    for _ in 0..2 {
        for i in 0..5 {
            s.send(i).unwrap();
        }
        assert!(s.is_full());
        assert!(s.try_send(5).unwrap_err().is_timeout());
        r.clear().unwrap();
        assert!(r.is_empty());
    }

    let (s, r) = unbounded::<()>();
    s.send(()).unwrap();
    r.clear().unwrap();
    s.send(()).unwrap();
    assert_eq!(r.len(), 1);
}

#[test]
fn clear_message_drop_can_use_the_channel() {
    struct Reenter(Sender<Option<Reenter>>);
    impl Drop for Reenter {
        fn drop(&mut self) {
            assert!(self.0.try_send(None).is_ok());
        }
    }
    let (s, r) = bounded(4);
    s.send(Some(Reenter(s.clone()))).unwrap();
    s.send(Some(Reenter(s.clone()))).unwrap();
    r.clear().unwrap();
    // Each dropped message has sent a new one, after the clear
    assert_eq!(r.len(), 2);
}

#[test]
fn clear_races_send_timeout() {
    let (s, r) = bounded::<[usize; 4]>(0);
    let running = Arc::new(AtomicUsize::new(4));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let s = s.clone();
            let running = running.clone();
            thread::spawn(move || {
                for i in 0..2000 {
                    let _ = s.send_timeout([i; 4], Duration::from_micros(20));
                }
                running.fetch_sub(1, Ordering::SeqCst);
            })
        })
        .collect();
    while running.load(Ordering::SeqCst) > 0 {
        r.clear().unwrap();
    }
    for h in handles {
        h.join().unwrap();
    }
}

#[test]
fn clear_completes_senders_when_message_drop_panics() {
    struct Bomb(bool);
    impl Drop for Bomb {
        fn drop(&mut self) {
            if self.0 && !thread::panicking() {
                panic!("message dropped");
            }
        }
    }
    // A panicking message in the queue, and one in the hand of the first
    // of three blocked senders.
    let (s, r) = bounded::<Bomb>(1);
    s.send(Bomb(true)).unwrap();
    let (done, finished) = std::sync::mpsc::channel();
    for i in 0..3 {
        let s = s.clone();
        let done = done.clone();
        thread::spawn(move || {
            // Senders are queued in order of their arrival
            thread::sleep(Duration::from_millis(50 * i));
            done.send(s.send(Bomb(i == 0)).is_ok()).unwrap();
        });
    }
    thread::sleep(Duration::from_millis(300));
    let r2 = r.clone();
    assert!(thread::spawn(move || r2.clear()).join().is_err());
    for _ in 0..3 {
        assert!(finished.recv_timeout(Duration::from_secs(5)).unwrap());
    }
    assert_eq!(r.len(), 0);
    s.send(Bomb(false)).unwrap();
    assert!(r.recv().is_ok());
}

#[test]
fn drain_into_keeps_senders_when_reserve_panics() {
    use std::panic::{catch_unwind, AssertUnwindSafe};

    let (s, r) = bounded::<()>(0);
    let t = thread::spawn(move || s.send(()));
    // let the sender reach the waitlist
    delay();
    // a vector that cannot take one more element: reserving room for the
    // message of the waiting sender panics with a capacity overflow
    let mut full = vec![(); usize::MAX];
    assert!(catch_unwind(AssertUnwindSafe(|| r.drain_into(&mut full))).is_err());
    assert!(catch_unwind(AssertUnwindSafe(|| {
        r.drain_into_blocking(&mut full)
    }))
    .is_err());
    // the sender was not detached by the failed drains, a receive still
    // completes it
    assert_eq!(r.recv_timeout(Duration::from_secs(5)), Ok(()));
    t.join().unwrap().unwrap();
}

#[test]
fn iter_blocks_until_senders_are_gone() {
    for cap in [Some(0), Some(1), Some(10), None] {
        let (s, r) = new::<usize>(cap);
        let t = thread::spawn(move || {
            for i in 0..100 {
                s.send(i).unwrap();
            }
        });
        let mut iter = r.iter();
        for i in 0..100 {
            assert_eq!(iter.next(), Some(i));
        }
        assert_eq!(iter.next(), None);
        assert_eq!(iter.next(), None);
        t.join().unwrap();
        // the receiver was only borrowed
        assert!(r.is_terminated());
    }
}

#[test]
fn iter_by_reference() {
    let (s, r) = bounded::<usize>(4);
    for i in 0..4 {
        s.send(i).unwrap();
    }
    drop(s);
    let mut received = Vec::new();
    for message in &r {
        received.push(message);
    }
    assert_eq!(received, [0, 1, 2, 3]);
    assert_eq!(r.recv(), Err(ReceiveError()));
}

#[test]
fn iter_ends_on_close() {
    let (s, r) = bounded::<usize>(4);
    s.send(1).unwrap();
    let mut iter = r.iter();
    assert_eq!(iter.next(), Some(1));
    s.close().unwrap();
    assert_eq!(iter.next(), None);
}

#[test]
fn try_iter_never_blocks() {
    let (s, r) = bounded::<usize>(2);
    assert_eq!(r.try_iter().next(), None);
    s.send(1).unwrap();
    s.send(2).unwrap();
    // a sender waiting on the full queue is received too
    let s2 = s.clone();
    let t = thread::spawn(move || s2.send(3).unwrap());
    delay();
    let mut iter = r.try_iter();
    assert_eq!(iter.by_ref().collect::<Vec<_>>(), [1, 2, 3]);
    t.join().unwrap();
    // not fused: messages sent later are returned
    s.send(4).unwrap();
    assert_eq!(iter.next(), Some(4));
    assert_eq!(iter.next(), None);
    drop(s);
    assert_eq!(iter.next(), None);

    // rendezvous channel: only a waiting sender has a message
    let (s, r) = bounded::<usize>(0);
    assert_eq!(r.try_iter().next(), None);
    let t = thread::spawn(move || s.send(1).unwrap());
    delay();
    assert_eq!(r.try_iter().collect::<Vec<_>>(), [1]);
    t.join().unwrap();
}

#[test]
fn same_channel() {
    let (s, r) = bounded::<usize>(1);
    let (s2, r2) = bounded::<usize>(1);
    assert!(s.same_channel(&s));
    assert!(s.same_channel(&s.clone()));
    assert!(r.same_channel(&r.clone()));
    assert!(!s.same_channel(&s2));
    assert!(!r.same_channel(&r2));
    // closing the channel does not change its identity
    s.close().unwrap();
    assert!(s.same_channel(&s.clone()));
}

#[test]
fn error_conversions() {
    use kanal::{CloseError, ReceiveErrorTimeout};

    assert_eq!(
        SendTimeoutError::from(SendError(1)),
        SendTimeoutError::Closed(1)
    );
    assert_eq!(
        ReceiveErrorTimeout::from(ReceiveError()),
        ReceiveErrorTimeout::Closed
    );

    // `?` lifts the error of an operation without timeout
    fn relay(
        s: &Sender<usize>,
        r: &Receiver<usize>,
    ) -> Result<(), ReceiveErrorTimeout> {
        let first = r.recv()?;
        let second = r.recv_timeout(Duration::from_millis(1))?;
        let _ = s.try_send(first + second);
        Ok(())
    }
    let (s, r) = bounded::<usize>(1);
    s.send(1).unwrap();
    assert_eq!(relay(&s, &r), Err(ReceiveErrorTimeout::Timeout));
    drop(s);
    let (s, _r2) = bounded::<usize>(1);
    assert_eq!(relay(&s, &r), Err(ReceiveErrorTimeout::Closed));

    fn is_copy<T: Copy>() {}
    is_copy::<ReceiveError>();
    is_copy::<ReceiveErrorTimeout>();
    is_copy::<CloseError>();
}

#[test]
fn channel_is_unwind_safe() {
    use std::panic::{catch_unwind, RefUnwindSafe, UnwindSafe};

    fn is_unwind_safe<T: UnwindSafe + RefUnwindSafe>() {}
    // messages that are not unwind safe themselves do not matter
    is_unwind_safe::<Sender<std::cell::Cell<usize>>>();
    is_unwind_safe::<Receiver<std::cell::Cell<usize>>>();
    #[cfg(feature = "async")]
    {
        is_unwind_safe::<kanal::AsyncSender<std::cell::Cell<usize>>>();
        is_unwind_safe::<kanal::AsyncReceiver<std::cell::Cell<usize>>>();
    }

    // the channel works after a panic that unwinds through its users
    let (s, r) = bounded::<usize>(1);
    let caught = catch_unwind(|| {
        s.send(1).unwrap();
        // the receiver is alive, unwrapping the timeout error panics
        s.try_send(2).unwrap();
    });
    assert!(caught.is_err());
    assert_eq!(r.recv(), Ok(1));
    s.send(3).unwrap();
    assert_eq!(r.recv(), Ok(3));
}

#[test]
fn timeout_and_starvation_drop_accounting_stress() {
    for cap in [0usize, 1usize] {
        let (s, r) = bounded::<DropTester>(cap);
        let drops = Arc::new(AtomicUsize::new(0));
        let sent_ok = Arc::new(AtomicUsize::new(0));
        let recv_ok = Arc::new(AtomicUsize::new(0));
        let per_sender = 300usize;
        let n_senders = 4usize;

        let mut handles = Vec::new();
        for tid in 0..n_senders {
            let s = s.clone();
            let drops = drops.clone();
            let sent_ok = sent_ok.clone();
            handles.push(thread::spawn(move || {
                for i in 0..per_sender {
                    let msg =
                        DropTester::new(drops.clone(), tid * 1000 + i + 1);
                    match s.send_timeout(
                        msg,
                        Duration::from_micros(((i % 5) as u64) * 15),
                    ) {
                        Ok(()) => {
                            sent_ok.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(SendTimeoutError::Timeout(returned)) => {
                            drop(returned);
                        }
                        Err(SendTimeoutError::Closed(returned)) => {
                            drop(returned);
                            break;
                        }
                    }
                }
            }));
        }
        drop(s);

        for _ in 0..2 {
            let r = r.clone();
            let recv_ok = recv_ok.clone();
            handles.push(thread::spawn(move || loop {
                match r.recv_timeout(Duration::from_micros(30)) {
                    Ok(v) => {
                        recv_ok.fetch_add(1, Ordering::Relaxed);
                        drop(v);
                    }
                    Err(kanal::ReceiveErrorTimeout::Timeout) => {}
                    Err(kanal::ReceiveErrorTimeout::Closed) => break,
                }
            }));
        }
        drop(r);

        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(
            sent_ok.load(Ordering::Relaxed),
            recv_ok.load(Ordering::Relaxed)
        );
        assert_eq!(drops.load(Ordering::SeqCst), n_senders * per_sender);
    }
}
