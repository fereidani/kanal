// Not compiled under loom: these tests use real threads, real time and
// tokio; the loom models live in tests/loom.rs.
#![cfg(not(loom))]

#[cfg(feature = "async")]
mod utils;
#[cfg(feature = "async")]
mod asyncs {
    use std::{
        collections::VecDeque,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        time::Duration,
    };

    use futures_core::FusedStream;
    use kanal::{
        bounded_async, bounded_lazy_async, unbounded_async, AsyncReceiver,
        AsyncSender, ReceiveError, SendError,
    };

    use crate::utils::*;

    fn new<T>(cap: Option<usize>) -> (AsyncSender<T>, AsyncReceiver<T>) {
        match cap {
            None => unbounded_async(),
            Some(cap) => bounded_async(cap),
        }
    }

    macro_rules! mpmc_dyn {
        ($pre:stmt,$new:expr,$cap:expr) => {
            let (tx, rx) = new($cap);
            let mut list = Vec::new();
            for _ in 0..THREADS {
                let tx = tx.clone();
                $pre
                let h = tokio::spawn(async move {
                    for _i in 0..MESSAGES / THREADS {
                        tx.send($new).await.unwrap();
                    }
                });
                list.push(h);
            }

            for _ in 0..THREADS {
                let rx = rx.clone();
                let h = tokio::spawn(async move {
                    for _i in 0..MESSAGES / THREADS {
                        rx.recv().await.unwrap();
                    }
                });
                list.push(h);
            }

            for h in list {
                h.await.unwrap();
            }
        };
    }

    macro_rules! integrity_test {
        ($zero:expr,$ones:expr) => {
            let (tx, rx) = new(Some(0));
            tokio::spawn(async move {
                for _ in 0..MESSAGES {
                    tx.send($zero).await.unwrap();
                    tx.send($ones).await.unwrap();
                }
            });
            for _ in 0..MESSAGES {
                assert_eq!(rx.recv().await.unwrap(), $zero);
                assert_eq!(rx.recv().await.unwrap(), $ones);
            }
            let (tx, rx) = new(Some(1));
            tokio::spawn(async move {
                for _ in 0..MESSAGES {
                    tx.send($zero).await.unwrap();
                    tx.send($ones).await.unwrap();
                }
            });
            for _ in 0..MESSAGES {
                assert_eq!(rx.recv().await.unwrap(), $zero);
                assert_eq!(rx.recv().await.unwrap(), $ones);
            }
            let (tx, rx) = new(None);
            tokio::spawn(async move {
                for _ in 0..MESSAGES {
                    tx.send($zero).await.unwrap();
                    tx.send($ones).await.unwrap();
                }
            });
            for _ in 0..MESSAGES {
                assert_eq!(rx.recv().await.unwrap(), $zero);
                assert_eq!(rx.recv().await.unwrap(), $ones);
            }
        };
    }

    async fn mpsc(cap: Option<usize>) {
        let (tx, rx) = new(cap);
        let mut list = Vec::new();

        for _ in 0..THREADS {
            let tx = tx.clone();
            let h = tokio::spawn(async move {
                for _i in 0..MESSAGES / THREADS {
                    tx.send(Box::new(1)).await.unwrap();
                }
            });
            list.push(h);
        }

        for _ in 0..MESSAGES {
            assert_eq!(rx.recv().await.unwrap(), Box::new(1));
        }

        for h in list {
            h.await.unwrap();
        }
    }

    async fn seq(cap: Option<usize>) {
        let (tx, rx) = new(cap);

        for _i in 0..MESSAGES {
            tx.send(Box::new(1)).await.unwrap();
        }

        for _ in 0..MESSAGES {
            assert_eq!(rx.recv().await.unwrap(), Box::new(1));
        }
    }

    async fn spsc(cap: Option<usize>) {
        let (tx, rx) = new(cap);

        tokio::spawn(async move {
            for _i in 0..MESSAGES {
                tx.send(Box::new(1)).await.unwrap();
            }
        });

        for _ in 0..MESSAGES {
            assert_eq!(rx.recv().await.unwrap(), Box::new(1));
        }
    }

    async fn mpmc(cap: Option<usize>) {
        let (tx, rx) = new(cap);
        let mut list = Vec::new();
        for _ in 0..THREADS {
            let tx = tx.clone();
            let h = tokio::spawn(async move {
                for _i in 0..MESSAGES / THREADS {
                    tx.send(Box::new(1)).await.unwrap();
                }
            });
            list.push(h);
        }

        for _ in 0..THREADS {
            let rx = rx.clone();
            let h = tokio::spawn(async move {
                for _i in 0..MESSAGES / THREADS {
                    rx.recv().await.unwrap();
                }
            });
            list.push(h);
        }

        for h in list {
            h.await.unwrap();
        }
    }

    #[tokio::test]
    async fn integrity_u8() {
        integrity_test!(0u8, !0u8);
    }

    #[tokio::test]
    async fn integrity_u16() {
        integrity_test!(0u16, !0u16);
    }

    #[tokio::test]
    async fn integrity_u32() {
        integrity_test!(0u32, !0u32);
    }

    #[tokio::test]
    async fn integrity_usize() {
        integrity_test!(0u64, !0u64);
    }

    #[tokio::test]
    async fn integrity_big() {
        integrity_test!((0u64, 0u64, 0u64, 0u64), (!0u64, !0u64, !0u64, !0u64));
    }

    #[tokio::test]
    async fn integrity_string() {
        integrity_test!("", "not empty");
    }

    #[tokio::test]
    async fn integrity_padded_rust() {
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

    #[tokio::test]
    async fn integrity_padded_c() {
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

    #[tokio::test]
    async fn drop_test() {
        let counter = Arc::new(AtomicUsize::new(0));
        mpmc_dyn!(let counter=counter.clone(),DropTester::new(counter.clone(), 10), Some(1));
        assert_eq!(counter.load(Ordering::SeqCst), MESSAGES);
    }

    #[tokio::test]
    async fn drop_test_in_signal() {
        let (s, r) = new(Some(10));

        let counter = Arc::new(AtomicUsize::new(0));
        let mut list = Vec::new();
        for _ in 0..10 {
            let counter = counter.clone();
            let s = s.clone();
            let c = tokio::spawn(async move {
                let _ = s.send(DropTester::new(counter, 1234)).await;
            });
            list.push(c);
        }
        r.close().unwrap();
        for c in list {
            c.await.unwrap();
        }
        assert_eq!(counter.load(Ordering::SeqCst), 10_usize);
    }

    // Channel logic tests
    #[tokio::test]
    async fn recv_from_half_closed_queue() {
        let (tx, rx) = new(Some(1));
        tx.send(Box::new(1)).await.unwrap();
        drop(tx);
        // it's ok to receive data from queue of half closed channel
        assert_eq!(rx.recv().await.unwrap(), Box::new(1));
    }

    #[tokio::test]
    async fn recv_from_half_closed_channel() {
        let (tx, rx) = new::<u64>(Some(1));
        drop(tx);
        assert_eq!(rx.recv().await.err().unwrap(), ReceiveError());
    }

    #[tokio::test]
    async fn recv_from_closed_channel() {
        let (tx, rx) = new::<u64>(Some(1));
        tx.close().unwrap();
        assert_eq!(rx.recv().await.err().unwrap(), ReceiveError());
    }

    #[tokio::test]
    async fn recv_from_closed_channel_queue() {
        let (tx, rx) = new(Some(1));
        tx.send(Box::new(1)).await.unwrap();
        tx.close().unwrap();
        // it's not possible to read data from queue of fully closed channel
        assert_eq!(rx.recv().await.err().unwrap(), ReceiveError());
    }

    #[tokio::test]
    async fn send_to_half_closed_channel() {
        let (tx, rx) = new(Some(1));
        drop(rx);
        assert!(matches!(
            tx.send(Box::new(1)).await.err().unwrap(),
            SendError(_)
        ));
    }

    #[tokio::test]
    async fn send_to_closed_channel() {
        let (tx, rx) = new(Some(1));
        rx.close().unwrap();
        assert!(matches!(
            tx.send(Box::new(1)).await.err().unwrap(),
            SendError(_)
        ));
    }

    // Drop tests
    #[tokio::test]
    async fn recv_abort_test() {
        let (_s, r) = new::<DropTester>(Some(10));

        let mut list = Vec::new();
        for _ in 0..10 {
            let r = r.clone();
            let c = tokio::spawn(async move {
                if r.recv().await.is_ok() {
                    panic!("should not be ok");
                }
            });
            list.push(c);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        for c in list {
            c.abort();
        }
        r.close().unwrap();
    }

    // Drop tests
    #[tokio::test]
    async fn send_abort_test() {
        let (s, r) = new::<DropTester>(Some(0));
        let counter = Arc::new(AtomicUsize::new(0));
        let mut list = Vec::new();
        for _ in 0..10 {
            let s = s.clone();
            let counter = counter.clone();
            let c = tokio::spawn(async move {
                if s.send(DropTester::new(counter, 1234)).await.is_ok() {
                    panic!("should not be ok");
                }
            });
            list.push(c);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        for c in list {
            c.abort();
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 10_usize);
        r.close().unwrap();
    }

    #[tokio::test]
    async fn drop_test_in_queue() {
        let (s, r) = new(Some(10));

        let counter = Arc::new(AtomicUsize::new(0));
        let mut list = Vec::new();
        for _ in 0..10 {
            let counter = counter.clone();
            let s = s.clone();
            let c = tokio::spawn(async move {
                let _ = s.send(DropTester::new(counter, 1234)).await;
            });
            list.push(c);
        }
        for c in list {
            c.await.unwrap();
        }
        r.close().unwrap();
        assert_eq!(counter.load(Ordering::SeqCst), 10_usize);
    }

    #[tokio::test]
    async fn drop_test_in_unused_send_signal() {
        let (s, r) = new(Some(10));

        let counter = Arc::new(AtomicUsize::new(0));
        for _ in 0..10 {
            let counter = counter.clone();
            drop(s.send(DropTester::new(counter, 1234)));
        }
        r.close().unwrap();
        assert_eq!(counter.load(Ordering::SeqCst), 10);
    }

    #[tokio::test]
    async fn drop_test_in_unused_recv_signal() {
        let (s, r) = new::<usize>(Some(10));

        for _ in 0..10 {
            drop(r.recv());
        }
        s.close().unwrap();
    }

    #[tokio::test]
    async fn recv_future_drop_preserves_rendezvous_message() {
        let (s, r) = new::<usize>(Some(0));
        let mut fut = Box::pin(r.recv());
        // register the receive signal in the waitlist
        assert!(futures::poll!(fut.as_mut()).is_pending());
        // the sender completes by delivering directly into the registered
        // future
        s.send(1).await.unwrap();
        // cancelling the future after the delivery must preserve the message
        drop(fut);
        assert_eq!(r.recv().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn recv_future_drop_redispatches_to_waiting_receiver() {
        let (s, r) = new::<usize>(Some(0));
        let mut fut1 = Box::pin(r.recv());
        assert!(futures::poll!(fut1.as_mut()).is_pending());
        // delivered directly into fut1
        s.send(1).await.unwrap();
        let mut fut2 = Box::pin(r.recv());
        assert!(futures::poll!(fut2.as_mut()).is_pending());
        // cancelling fut1 must hand the message over to the waiting fut2
        drop(fut1);
        match futures::poll!(fut2.as_mut()) {
            std::task::Poll::Ready(v) => assert_eq!(v.unwrap(), 1),
            std::task::Poll::Pending => panic!("message was not redispatched"),
        }
    }

    #[tokio::test]
    async fn recv_future_drop_conserves_message_drop_count() {
        let counter = Arc::new(AtomicUsize::new(0));
        {
            let (s, r) = new(Some(0));
            let mut fut = Box::pin(r.recv());
            assert!(futures::poll!(fut.as_mut()).is_pending());
            s.send(DropTester::new(counter.clone(), 7)).await.unwrap();
            drop(fut);
            // the message survived the cancellation and is received exactly
            // once
            let v = r.recv().await.unwrap();
            assert_eq!(counter.load(Ordering::SeqCst), 0);
            drop(v);
        }
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn send_many_drop_reclaims_in_flight_element() {
        let (s, r) = new::<usize>(Some(0));
        let mut elements: VecDeque<usize> = (0..4).collect();
        {
            let mut fut = Box::pin(s.send_many(&mut elements));
            // rendezvous channel with no receiver: the first element moves
            // into the wait queue
            assert!(futures::poll!(fut.as_mut()).is_pending());
        }
        // cancellation must reclaim the in-flight element into the deque
        assert_eq!(elements, VecDeque::from(vec![0, 1, 2, 3]));
        drop(r);
    }

    #[tokio::test]
    async fn futures_are_fused_after_completion() {
        use futures_core::FusedFuture;
        let (s, r) = new::<usize>(Some(1));
        let mut send_fut = Box::pin(s.send(1));
        assert!(!send_fut.is_terminated());
        assert!(futures::poll!(send_fut.as_mut()).is_ready());
        assert!(send_fut.is_terminated());
        let mut recv_fut = Box::pin(r.recv());
        assert!(!recv_fut.is_terminated());
        assert!(futures::poll!(recv_fut.as_mut()).is_ready());
        assert!(recv_fut.is_terminated());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn aggressive_recv_cancellation_loses_no_messages() {
        const N: usize = if cfg!(miri) { 16 } else { 1000 };
        let (s, r) = new::<usize>(Some(0));
        let sender = tokio::spawn(async move {
            for i in 0..N {
                s.send(i).await.unwrap();
            }
        });
        let mut sum = 0usize;
        let mut received = 0usize;
        while received < N {
            {
                let mut fut = Box::pin(r.recv());
                if let std::task::Poll::Ready(v) = futures::poll!(fut.as_mut())
                {
                    sum += v.unwrap();
                    received += 1;
                    continue;
                }
                // fut dropped here, racing a possible in-flight delivery
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(sum, (0..N).sum::<usize>());
        sender.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn select_cancellation_loses_no_messages() {
        const N: usize = if cfg!(miri) { 16 } else { 1000 };
        let (s, r) = new::<usize>(Some(0));
        let sender = tokio::spawn(async move {
            for i in 0..N {
                s.send(i).await.unwrap();
            }
        });
        let mut sum = 0usize;
        let mut received = 0usize;
        while received < N {
            tokio::select! {
                v = r.recv() => {
                    sum += v.unwrap();
                    received += 1;
                }
                _ = tokio::task::yield_now() => {}
            }
        }
        assert_eq!(sum, (0..N).sum::<usize>());
        sender.await.unwrap();
    }

    #[tokio::test]
    async fn recv_future_drop_after_close_drops_message() {
        let counter = Arc::new(AtomicUsize::new(0));
        let (s, r) = new(Some(0));
        let mut fut = Box::pin(r.recv());
        assert!(futures::poll!(fut.as_mut()).is_pending());
        // delivered directly into the registered future
        s.send(DropTester::new(counter.clone(), 7)).await.unwrap();
        r.close().unwrap();
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        // nobody can receive from the closed channel anymore, so the
        // cancelled future must drop the message instead of parking it in
        // the channel until the last instance is gone
        drop(fut);
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        assert_eq!(r.len(), 0);
    }

    #[tokio::test]
    async fn iter_stays_fused_after_requeue() {
        let (s, r) = new::<usize>(Some(0));
        let mut fut = Box::pin(r.recv());
        assert!(futures::poll!(fut.as_mut()).is_pending());
        // delivered directly into the registered future
        s.send(1).await.unwrap();
        drop(s);
        let sync_r = r.clone_sync();
        let mut iter = sync_r.iter();
        // no sender and nothing in the queue
        assert_eq!(iter.next(), None);
        // the cancelled future puts its message back to the queue
        drop(fut);
        assert_eq!(r.len(), 1);
        assert_eq!(iter.next(), None);
        assert_eq!(sync_r.recv(), Ok(1));
    }

    #[test]
    fn same_channel_async() {
        let (s, r) = new::<usize>(Some(1));
        let (s2, r2) = new::<usize>(Some(1));
        assert!(s.same_channel(&s.clone()));
        assert!(r.same_channel(&r.clone()));
        assert!(s.same_channel(s.clone_sync().as_async()));
        assert!(r.as_sync().same_channel(&r.clone_sync()));
        assert!(!s.same_channel(&s2));
        assert!(!r.same_channel(&r2));
    }

    #[tokio::test]
    async fn recv_future_drop_requeue_keeps_full_channel_full() {
        let (s, r) = new::<usize>(Some(1));
        let mut fut = Box::pin(r.recv());
        assert!(futures::poll!(fut.as_mut()).is_pending());
        // delivered directly into the registered future
        s.send(1).await.unwrap();
        // takes the only slot of the queue
        s.send(2).await.unwrap();
        assert!(s.is_full());
        // the re-queued message holds the queue one above the capacity
        drop(fut);
        assert_eq!(r.len(), 2);
        assert!(s.is_full());
        assert!(s.try_send(3).unwrap_err().is_timeout());
        assert_eq!(r.recv().await.unwrap(), 1);
        assert_eq!(r.recv().await.unwrap(), 2);
    }

    #[tokio::test]
    async fn drop_test_send_to_closed() {
        let (s, r) = new(Some(10));
        r.close().unwrap();
        let counter = Arc::new(AtomicUsize::new(0));
        for _ in 0..10 {
            let counter = counter.clone();
            let _ = s.send(DropTester::new(counter, 1234)).await;
        }
        assert_eq!(counter.load(Ordering::SeqCst), 10_usize);
    }

    #[tokio::test]
    async fn drop_test_send_to_half_closed() {
        let (s, r) = new(Some(10));
        drop(r);
        let counter = Arc::new(AtomicUsize::new(0));
        for _ in 0..10 {
            let counter = counter.clone();
            let _ = s.send(DropTester::new(counter, 1234)).await;
        }
        assert_eq!(counter.load(Ordering::SeqCst), 10_usize);
    }

    #[tokio::test]
    async fn vec_test() {
        mpmc_dyn!({}, vec![1, 2, 3], Some(1));
    }

    async fn send_many(channel_size: Option<usize>) {
        let (s, r) = new(channel_size);
        tokio::spawn(async move {
            let mut msgs = (0..MESSAGES).collect::<VecDeque<usize>>();
            s.send_many(&mut msgs).await.unwrap();
        });
        for i in 0..MESSAGES {
            assert_eq!(r.recv().await.unwrap(), i);
        }
    }

    #[tokio::test]
    async fn send_many_0() {
        send_many(Some(0)).await;
    }

    #[tokio::test]
    async fn send_many_1() {
        send_many(Some(1)).await;
    }

    #[tokio::test]
    async fn send_many_u() {
        send_many(None).await;
    }

    #[tokio::test]
    async fn one_msg() {
        let (s, r) = bounded_async::<u8>(1);
        s.send(0).await.unwrap();
        assert_eq!(r.recv().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn two_msg_0() {
        two_msg(0).await;
    }
    #[tokio::test]
    async fn two_msg_1() {
        two_msg(1).await;
    }
    #[tokio::test]
    async fn two_msg_2() {
        two_msg(2).await;
    }

    #[tokio::test]
    async fn mpsc_0() {
        mpsc(Some(0)).await;
    }

    #[tokio::test]
    async fn mpsc_n() {
        mpsc(Some(MESSAGES)).await;
    }

    #[tokio::test]
    async fn mpsc_u() {
        mpsc(None).await;
    }

    #[tokio::test]
    async fn mpmc_0() {
        mpmc(Some(0)).await;
    }

    #[tokio::test]
    async fn mpmc_n() {
        mpmc(Some(MESSAGES)).await;
    }

    #[tokio::test]
    async fn mpmc_u() {
        mpmc(None).await;
    }

    #[tokio::test]
    async fn spsc_0() {
        spsc(Some(0)).await;
    }

    #[tokio::test]
    async fn spsc_1() {
        spsc(Some(1)).await;
    }

    #[tokio::test]
    async fn spsc_n() {
        spsc(Some(MESSAGES)).await;
    }

    #[tokio::test]
    async fn spsc_u() {
        spsc(None).await;
    }

    #[tokio::test]
    async fn seq_n() {
        seq(Some(MESSAGES)).await;
    }

    #[tokio::test]
    async fn seq_u() {
        seq(None).await;
    }

    #[tokio::test]
    async fn stream() {
        use futures::stream::StreamExt;
        let (s, r) = new(Some(0));
        tokio::spawn(async move {
            for i in 0..MESSAGES {
                s.send(i).await.unwrap();
            }
        });
        let mut stream = r.stream();

        assert!(!stream.is_terminated());
        for i in 0..MESSAGES {
            assert_eq!(stream.next().await.unwrap(), i);
        }
        assert_eq!(stream.next().await, None);
        assert!(stream.is_terminated());
        assert_eq!(stream.next().await, None);
    }

    #[tokio::test]
    async fn stream_not_terminated_while_holding_delivered_message() {
        use futures::stream::StreamExt;
        let (s, r) = new::<usize>(Some(0));
        let mut stream = r.stream();
        // register the receive signal of the stream in the waitlist
        assert!(futures::poll!(stream.next()).is_pending());
        // delivered directly into the stream, then the send side closes
        // with an empty queue
        s.send(1).await.unwrap();
        drop(s);
        assert!(r.is_terminated());
        // the stream still has a message to yield, a fused consumer must
        // keep polling it
        assert!(!stream.is_terminated());
        assert_eq!(stream.next().await, Some(1));
        assert_eq!(stream.next().await, None);
        assert!(stream.is_terminated());
    }

    async fn two_msg(size: usize) {
        let (s, r) = bounded_async::<u8>(size);
        tokio::spawn(async move {
            s.send(0).await.unwrap();
            s.send(1).await.unwrap();
        });
        assert_eq!(r.recv().await.unwrap(), 0);
        assert_eq!(r.recv().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn spsc_overaligned_zst() {
        #[repr(align(1024))]
        struct Foo;

        let (tx, rx) = new(Some(0));

        tokio::spawn(async move {
            for _i in 0..MESSAGES {
                tx.send(Foo).await.unwrap();
            }
        });

        for _ in 0..MESSAGES {
            rx.recv().await.unwrap();
        }
    }

    // Regression test for a spurious early-termination bug in the async receive
    // future's "signal already shared" fallback. When the future was re-polled
    // while pending with a changed waker and the peer had already taken the
    // signal out of the wait list, the code used to set the signal state to
    // Done before calling blocking_wait(). Because Done is greater than
    // LOCKED_STARVATION, blocking_wait() returned false immediately and the
    // receiver reported a spurious error. Under stream().buffer_unordered()
    // with a yield this race fires continuously, ending the stream early
    // and deadlocking the synchronous producer on the next rendezvous.
    //
    // The race is timing dependent and is reliably triggered only under release
    // optimizations (the original bug report was release-only); the test never
    // produces a false failure, so running it in debug is harmless even though
    // it may not reproduce the race there.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_buffer_unordered_rendezvous_integrity() {
        use futures::StreamExt;

        #[derive(Debug)]
        struct Payload {
            id: u64,
            values: Vec<u64>,
        }

        // Miri's isolated clock advances with executed work rather than real
        // time, so the native item count can never finish inside any
        // real-time timeout there (observed: ~750 items burn the whole 30s
        // budget while progressing normally). A reduced count still
        // exercises the same handoff interleavings under Miri's scheduler
        // and still catches the protocol UB this test guards against.
        #[cfg(not(miri))]
        const N: u64 = 10_000;
        #[cfg(miri)]
        const N: u64 = 128;

        let (async_sender, receiver) = bounded_async::<Payload>(0);
        // Drive the producer from a synchronous sender on a dedicated thread,
        // then drop the async sender so only the sync producer remains.
        let sender = async_sender.as_sync().clone();
        drop(async_sender);

        let producer = std::thread::spawn(move || {
            for id in 0..N {
                sender
                    .send(Payload {
                        id,
                        values: vec![id; 16],
                    })
                    .unwrap();
            }
        });

        // A regression either ends the stream early (fewer than N items) or
        // deadlocks the rendezvous; the timeout makes both fail fast instead of
        // hanging the test runner. Under Miri the budget is virtual time, so a
        // generous value costs nothing on a passing run.
        let timeout = Duration::from_secs(if cfg!(miri) { 600 } else { 30 });
        let count = tokio::time::timeout(timeout, async {
            receiver
                .stream()
                .map(|payload| async move {
                    tokio::task::yield_now().await;
                    assert!(
                        payload.values.iter().all(|value| *value == payload.id),
                        "corrupted payload: {payload:?}"
                    );
                })
                .buffer_unordered(2)
                .count()
                .await
        })
        .await
        .expect("stream did not finish within timeout (deadlock regression?)");

        assert_eq!(count, N as usize, "stream ended early; lost messages");

        producer.join().expect("producer thread panicked");
    }

    // drain_into_blocking on the async receiver returns a DrainIntoFuture:
    // it must never block the runtime thread, resolve with everything
    // available in one batch, and otherwise wait for the first delivery.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_into_blocking_batches_messages() {
        const COUNT: usize = if cfg!(miri) { 64 } else { 10_000 };
        let (s, r) = new::<usize>(Some(16));

        let producer = tokio::spawn(async move {
            for i in 0..COUNT {
                s.send(i).await.unwrap();
            }
        });

        let mut buf = Vec::new();
        while buf.len() < COUNT {
            assert!(r.drain_into_blocking(&mut buf).await.unwrap() >= 1);
        }
        assert_eq!(buf.len(), COUNT);
        for (i, v) in buf.iter().enumerate() {
            assert_eq!(*v, i);
        }
        producer.await.unwrap();
    }

    // On a rendezvous channel every message goes through the
    // registered-signal path of DrainIntoFuture plus its opportunistic
    // second batch pass.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_into_blocking_rendezvous() {
        const COUNT: usize = if cfg!(miri) { 64 } else { 1_000 };
        let (s, r) = new::<usize>(Some(0));

        let producer = tokio::spawn(async move {
            for i in 0..COUNT {
                s.send(i).await.unwrap();
            }
        });

        let mut buf = Vec::new();
        while buf.len() < COUNT {
            assert!(r.drain_into_blocking(&mut buf).await.unwrap() >= 1);
        }
        for (i, v) in buf.iter().enumerate() {
            assert_eq!(*v, i);
        }
        producer.await.unwrap();
    }

    // The shared non-blocking drain_into remains available on the async
    // receiver and never waits.
    #[tokio::test]
    async fn drain_into_non_blocking_on_async_receiver() {
        let (s, r) = new::<usize>(Some(8));
        let mut buf = Vec::new();
        // nothing available: returns immediately with zero
        assert_eq!(r.drain_into(&mut buf).unwrap(), 0);
        for i in 0..4 {
            s.send(i).await.unwrap();
        }
        assert_eq!(r.drain_into(&mut buf).unwrap(), 4);
        assert_eq!(buf, vec![0, 1, 2, 3]);
    }

    #[tokio::test]
    async fn drain_into_blocking_terminated_errors() {
        let (s, r) = new::<usize>(Some(4));
        s.send(0).await.unwrap();
        drop(s);
        let mut buf = Vec::new();
        // queued data is still drained after the sender is gone
        assert_eq!(r.drain_into_blocking(&mut buf).await.unwrap(), 1);
        // now the channel is terminated
        assert!(r.drain_into_blocking(&mut buf).await.is_err());
        assert_eq!(buf, vec![0]);
    }

    // Lazily allocated bounded channel tests

    #[tokio::test]
    async fn bounded_lazy_enforces_upper_bound() {
        let (s, r) = bounded_lazy_async::<usize>(1, 4);
        assert!(s.is_bounded());
        assert_eq!(s.capacity(), 4);
        // the queue grows from its single initial slot up to the upper
        // bound, none of these sends has to wait
        for i in 0..4 {
            let mut fut = Box::pin(s.send(i));
            assert!(futures::poll!(fut.as_mut()).is_ready());
        }
        assert!(s.is_full());
        assert!(s.try_send(4).unwrap_err().is_timeout());
        // at the upper bound the send waits for the receiver
        let mut fut = Box::pin(s.send(4));
        assert!(futures::poll!(fut.as_mut()).is_pending());
        assert_eq!(r.len(), 4);
        assert_eq!(r.recv().await.unwrap(), 0);
        fut.await.unwrap();
        for i in 1..5 {
            assert_eq!(r.recv().await.unwrap(), i);
        }
        assert_eq!(r.try_recv().unwrap(), None);
    }

    #[tokio::test]
    async fn bounded_lazy_send_many() {
        let (s, r) = bounded_lazy_async::<usize>(2, 100);
        let h = tokio::spawn(async move {
            let mut msgs = (0..1000).collect::<VecDeque<usize>>();
            // fills the queue up to the upper bound in one step and waits
            // with the rest
            s.send_many(&mut msgs).await.unwrap();
            assert!(msgs.is_empty());
        });
        for i in 0..1000 {
            assert_eq!(r.recv().await.unwrap(), i);
        }
        h.await.unwrap();
        assert_eq!(r.recv().await, Err(ReceiveError()));
    }

    #[tokio::test]
    async fn bounded_lazy_drain_into_blocking() {
        let (s, r) = bounded_lazy_async::<usize>(0, 16);
        tokio::spawn(async move {
            for i in 0..1000 {
                s.send(i).await.unwrap();
            }
        });
        let mut buf = Vec::new();
        while buf.len() < 1000 {
            r.drain_into_blocking(&mut buf).await.unwrap();
        }
        assert_eq!(buf, (0..1000).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn bounded_lazy_drop_test_in_queue() {
        let counter = Arc::new(AtomicUsize::new(0));
        let (s, r) = bounded_lazy_async(1, 100);
        for _ in 0..100 {
            s.send(DropTester::new(counter.clone(), 1234))
                .await
                .unwrap();
        }
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        r.close().unwrap();
        assert_eq!(counter.load(Ordering::SeqCst), 100_usize);
    }

    #[tokio::test]
    async fn seq_lazy() {
        let (tx, rx) = bounded_lazy_async(0, MESSAGES);

        for _i in 0..MESSAGES {
            tx.send(Box::new(1)).await.unwrap();
        }

        for _ in 0..MESSAGES {
            assert_eq!(rx.recv().await.unwrap(), Box::new(1));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spsc_lazy() {
        let (tx, rx) = bounded_lazy_async(0, 1024);

        tokio::spawn(async move {
            for i in 0..MESSAGES {
                tx.send(Box::new(i)).await.unwrap();
            }
        });

        for i in 0..MESSAGES {
            assert_eq!(rx.recv().await.unwrap(), Box::new(i));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn mpmc_lazy() {
        let (tx, rx) = bounded_lazy_async(1, 64);
        let mut list = Vec::new();
        for _ in 0..THREADS {
            let tx = tx.clone();
            let h = tokio::spawn(async move {
                for _i in 0..MESSAGES / THREADS {
                    tx.send(Box::new(1)).await.unwrap();
                }
            });
            list.push(h);
        }

        for _ in 0..THREADS {
            let rx = rx.clone();
            let h = tokio::spawn(async move {
                for _i in 0..MESSAGES / THREADS {
                    assert_eq!(rx.recv().await.unwrap(), Box::new(1));
                }
            });
            list.push(h);
        }

        for h in list {
            h.await.unwrap();
        }
    }

    // Clear tests

    #[tokio::test]
    async fn clear_completes_suspended_senders() {
        let (s, r) = bounded_async::<usize>(1);
        s.send(0).await.unwrap();
        let mut first = Box::pin(s.send(1));
        let mut second = Box::pin(s.send(2));
        assert!(futures::poll!(first.as_mut()).is_pending());
        assert!(futures::poll!(second.as_mut()).is_pending());
        r.clear().unwrap();
        // the suspended sends complete as if their messages were received
        first.await.unwrap();
        second.await.unwrap();
        assert_eq!(r.len(), 0);
        assert_eq!(r.try_recv().unwrap(), None);
        // the channel stays open
        s.send(3).await.unwrap();
        assert_eq!(r.recv().await.unwrap(), 3);
    }

    #[tokio::test]
    async fn clear_discards_one_element_of_suspended_send_many() {
        let (s, r) = bounded_async::<usize>(0);
        let mut elements: VecDeque<usize> = (0..5).collect();
        let mut fut = Box::pin(s.send_many(&mut elements));
        assert!(futures::poll!(fut.as_mut()).is_pending());
        // only the element the future is offering is available to clear
        r.clear().unwrap();
        let (sent, received) = tokio::join!(fut, async {
            let mut received = Vec::new();
            for _ in 0..4 {
                received.push(r.recv().await.unwrap());
            }
            received
        });
        sent.unwrap();
        assert_eq!(received, vec![1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn clear_drops_each_message_once() {
        let counter = Arc::new(AtomicUsize::new(0));
        let (s, r) = bounded_async(2);
        s.send(DropTester::new(counter.clone(), 1)).await.unwrap();
        s.send(DropTester::new(counter.clone(), 2)).await.unwrap();
        let mut fut = Box::pin(s.send(DropTester::new(counter.clone(), 3)));
        assert!(futures::poll!(fut.as_mut()).is_pending());
        r.clear().unwrap();
        fut.await.unwrap();
        assert_eq!(counter.load(Ordering::SeqCst), 3);
        assert_eq!(r.clone_sync().clear(), Ok(()));
        r.close().unwrap();
        assert_eq!(r.clear(), Err(ReceiveError()));
        assert_eq!(counter.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn clear_races_cancelled_senders() {
        let (s, r) = bounded_async::<[usize; 4]>(0);
        let mut list = Vec::new();
        for _ in 0..4 {
            let s = s.clone();
            list.push(tokio::spawn(async move {
                for i in 0..2000 {
                    let _ = tokio::time::timeout(
                        Duration::from_micros(50),
                        s.send([i; 4]),
                    )
                    .await;
                }
            }));
        }
        drop(s);
        while r.sender_count() > 0 {
            r.clear().unwrap();
            tokio::task::yield_now().await;
        }
        for h in list {
            h.await.unwrap();
        }
    }
}
