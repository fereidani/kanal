use core::{
    cell::UnsafeCell, fmt::Debug, marker::PhantomPinned, pin::Pin, task::Poll,
};

use branches::unlikely;
use futures_core::{FusedFuture, FusedStream, Future, Stream};

use crate::{
    internal::{acquire_internal, Internal},
    signal::{AsyncSignal, DeferredNotify},
    AsyncReceiver, ReceiveError, SendError,
};

#[repr(u8)]
#[derive(PartialEq, Clone, Copy)]
pub(crate) enum FutureState {
    Unregistered,
    Pending,
    Success,
    Failure,
    Done,
}

#[cold]
fn mark_branch_unlikely() {}

#[allow(unused)]
impl FutureState {
    #[inline(always)]
    fn is_pending(&self) -> bool {
        *self == FutureState::Pending
    }

    #[inline(always)]
    fn is_done(&self) -> bool {
        *self == FutureState::Done
    }

    #[inline(always)]
    fn is_unregistered(&self) -> bool {
        *self == FutureState::Unregistered
    }

    #[inline(always)]
    fn is_success(&self) -> bool {
        *self == FutureState::Success
    }

    #[inline(always)]
    fn is_failure(&self) -> bool {
        *self == FutureState::Failure
    }
}

/// SendFuture is a future for sending an object to a channel asynchronously.
/// It must be polled to complete the send operation.
///
/// # Cancel safety
///
/// Dropping an incomplete `SendFuture` (e.g. when it loses a `select!`
/// race) never loses the message into the void: either the send is
/// cancelled and the message is dropped in place, or a receiver had
/// already committed to taking it, in which case the delivery completes.
/// Note that a cancelled send therefore may still deliver its message.
#[must_use = "futures do nothing unless you .await or poll them"]
pub struct SendFuture<'a, T> {
    internal: &'a Internal<T>,
    sig: AsyncSignal<T>,
    _pinned: PhantomPinned,
}

impl<T> Debug for SendFuture<'_, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "SendFuture {{ .. }}")
    }
}

impl<T> Drop for SendFuture<'_, T> {
    fn drop(&mut self) {
        let state = self.sig.state();
        if unlikely(!state.is_done()) {
            // If we are still pending, try to cancel the send operation.
            // Cancellation succeeds → we still own the data and must drop it.
            // Otherwise the receiver may already own the payload; we wait for
            // it to finish before dropping the future.
            let mut need_drop = true;

            if state.is_pending()
                && acquire_internal(self.internal)
                    .cancel_send_signal(self.sig.as_tagged_ptr())
            {
                // Cancellation succeeded – we still own the data.
                need_drop = true;
            } else if !state.is_unregistered() && self.sig.blocking_wait() {
                // A receiver has taken ownership; it will drop the data.
                need_drop = false;
            }

            if need_drop {
                // SAFETY: the payload has never been moved out of the signal.
                unsafe { self.sig.drop_data() };
            }
        }
    }
}

impl<'a, T> SendFuture<'a, T> {
    /// Creates a new SendFuture with the given internal channel and data.
    #[inline(always)]
    pub(crate) fn new(internal: &'a Internal<T>, data: T) -> Self {
        SendFuture {
            internal,
            sig: AsyncSignal::new_send(data),
            _pinned: PhantomPinned,
        }
    }
    #[inline(always)]
    pub(crate) fn new_finished(internal: &'a Internal<T>) -> Self {
        SendFuture {
            internal,
            sig: AsyncSignal::new_send_finished(),
            _pinned: PhantomPinned,
        }
    }
}

impl<T> Future for SendFuture<'_, T> {
    type Output = Result<(), SendError<T>>;

    #[inline(always)]
    fn poll(
        self: Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };

        match this.sig.state() {
            FutureState::Unregistered => {
                let cap = this.internal.capacity();
                let mut internal = acquire_internal(this.internal);
                if unlikely(internal.recv_count == 0) {
                    drop(internal);
                    this.sig.set_state_relaxed(FutureState::Done);
                    // SAFETY: the data failed to move, we can safely return it
                    // to user
                    unsafe {
                        return Poll::Ready(Err(SendError(
                            this.sig.assume_init(),
                        )));
                    }
                }
                if let Some(first) = internal.next_recv() {
                    drop(internal);
                    this.sig.set_state_relaxed(FutureState::Done);
                    // SAFETY: data is inited and available from constructor
                    unsafe { first.send(this.sig.assume_init()) }
                    return Poll::Ready(Ok(()));
                }
                if cap > 0 && internal.queue.len() < cap {
                    this.sig.set_state_relaxed(FutureState::Done);
                    // SAFETY: data is inited and available from constructor
                    internal.enqueue(unsafe { this.sig.assume_init() }, cap);
                    drop(internal);
                    return Poll::Ready(Ok(()));
                }
                this.sig.set_state(FutureState::Pending);
                // SAFETY: waker is empty, it is safe to init it here
                unsafe {
                    this.sig.update_waker(cx.waker());
                }
                // send directly to the waitlist
                internal.push_signal(this.sig.dynamic_ptr());
                drop(internal);
                Poll::Pending
            }
            FutureState::Success => {
                this.sig.set_state_relaxed(FutureState::Done);
                Poll::Ready(Ok(()))
            }
            FutureState::Pending => {
                mark_branch_unlikely();
                let waker = cx.waker();
                // SAFETY: signal waker is valid as we inited it in future
                // pending state
                if unlikely(unsafe { !this.sig.will_wake(waker) }) {
                    // Waker is changed and we need to update waker in the
                    // waiting list
                    let internal = acquire_internal(this.internal);
                    if internal.send_signal_exists(this.sig.as_tagged_ptr()) {
                        // SAFETY: signal is not shared with other thread yet so
                        // it's safe to update waker
                        // locally
                        unsafe {
                            this.sig.update_waker(waker);
                        }
                        drop(internal);
                        return Poll::Pending;
                    }
                    drop(internal);
                    // The signal was already popped from the wait list by a
                    // receiver, so it is no longer safe to
                    // update the waker. The receiver is
                    // committed to reading (or terminating) the signal, so wait
                    // synchronously for the result. The state must NOT be set
                    // to Done before waiting: Done is
                    // greater than LOCKED_STARVATION, which would
                    // make blocking_wait return false immediately and report a
                    // spurious error (and reclaim data that
                    // was in fact delivered).
                    let delivered = this.sig.blocking_wait();
                    this.sig.set_state_relaxed(FutureState::Done);
                    if delivered {
                        return Poll::Ready(Ok(()));
                    }
                    // the data failed to move, we can safely return it to user
                    Poll::Ready(Err(SendError(unsafe {
                        this.sig.assume_init()
                    })))
                } else {
                    Poll::Pending
                }
            }
            FutureState::Failure => {
                mark_branch_unlikely();
                this.sig.set_state_relaxed(FutureState::Done);
                // SAFETY: the data failed to move, we can safely return it to
                // user
                Poll::Ready(Err(SendError(unsafe { this.sig.assume_init() })))
            }
            FutureState::Done => {
                mark_branch_unlikely();
                panic!("polled after result is already returned")
            }
        }
    }
}

impl<T> FusedFuture for SendFuture<'_, T> {
    #[inline(always)]
    fn is_terminated(&self) -> bool {
        self.sig.state().is_done()
    }
}

/// ReceiveFuture is a future for receiving an object from a channel
/// asynchronously. It must be polled to complete the receive operation.
///
/// # Cancel safety
///
/// Dropping an incomplete `ReceiveFuture` (e.g. when it loses a `select!`
/// race) never loses a message: if a sender had already delivered a
/// message into the cancelled future, the message is handed to the next
/// waiting receiver, or re-queued at the front of the channel queue
/// otherwise, preserving FIFO order. The re-queue may transiently hold
/// one message above the channel capacity, even for rendezvous channels.
#[must_use = "futures do nothing unless you .await or poll them"]
pub struct ReceiveFuture<'a, T> {
    is_stream: bool,
    internal: &'a Internal<T>,
    sig: AsyncSignal<T>,
    _pinned: PhantomPinned,
}

impl<T> Drop for ReceiveFuture<'_, T> {
    fn drop(&mut self) {
        let state = self.sig.state();
        if unlikely(!state.is_done()) {
            // try to cancel the signal if we are still waiting
            if state.is_pending()
                && acquire_internal(self.internal)
                    .cancel_recv_signal(self.sig.as_tagged_ptr())
            {
                // signal canceled
                return;
            }
            // we failed to cancel the signal,
            // either it is unregistered or a sender got signal ownership,
            // receiver should wait until the response
            if !state.is_unregistered() && self.sig.blocking_wait() {
                // A sender committed a message into this future, but the
                // future is cancelled before returning it (e.g. it lost a
                // select! race). The sender already observed a successful
                // delivery, so the message must survive: hand it to the next
                // waiting receiver if one exists, otherwise re-queue it at
                // the front of the channel queue. The re-queue may hold one
                // message above the channel capacity (even for rendezvous
                // channels); every receive path drains the queue first,
                // preserving FIFO order.
                let cap = self.internal.capacity();
                let mut internal = acquire_internal(self.internal);
                if unlikely(internal.recv_count == 0) {
                    // The channel was closed after the delivery: no receive
                    // can succeed anymore, so a re-queued message would stay
                    // out of reach until the last channel instance is gone.
                    // Drop it like close() dropped the queued messages,
                    // outside of the critical section.
                    drop(internal);
                    // SAFETY: the message was delivered into this future and
                    // never moved out
                    unsafe { self.sig.drop_data() }
                } else if let Some(receiver) = internal.next_recv() {
                    drop(internal);
                    // SAFETY: the message was delivered into this future and
                    // never moved out; the detached receiver signal is owned
                    // and completed exactly once
                    unsafe { receiver.send(self.sig.assume_init()) }
                } else {
                    // SAFETY: the message was delivered into this future and
                    // never moved out
                    internal
                        .requeue_front(unsafe { self.sig.assume_init() }, cap);
                }
            }
        }
    }
}

impl<T> Debug for ReceiveFuture<'_, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "ReceiveFuture {{ .. }}")
    }
}

impl<'a, T> ReceiveFuture<'a, T> {
    #[inline(always)]
    pub(crate) fn new_ref(internal: &'a Internal<T>) -> Self {
        Self {
            sig: AsyncSignal::new_recv(),
            internal,
            is_stream: false,
            _pinned: PhantomPinned,
        }
    }
}

impl<T> Future for ReceiveFuture<'_, T> {
    type Output = Result<T, ReceiveError>;

    #[inline(always)]
    fn poll(
        self: Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };

        loop {
            return match this.sig.state() {
                FutureState::Unregistered => {
                    let cap = this.internal.capacity();
                    let mut internal = acquire_internal(this.internal);
                    if unlikely(internal.recv_count == 0) {
                        drop(internal);
                        this.sig.set_state_relaxed(FutureState::Done);
                        return Poll::Ready(Err(ReceiveError()));
                    }
                    if cap > 0 {
                        if let Some(v) = internal.queue.pop_front() {
                            // if there is a sender take its data and push it
                            // into the queue, deferring its wakeup to after
                            // unlock
                            let notify = match internal.next_send() {
                                Some(t) => {
                                    let (data, notify) =
                                        unsafe { t.recv_deferred() };
                                    internal.queue.push_back(data);
                                    notify
                                }
                                None => DeferredNotify::None,
                            };
                            drop(internal);
                            this.sig.set_state_relaxed(FutureState::Done);
                            notify.notify();
                            return Poll::Ready(Ok(v));
                        }
                    } else if unlikely(!internal.queue.is_empty()) {
                        // A message delivered into a cancelled ReceiveFuture
                        // was re-queued by its drop; even rendezvous channels
                        // must consume it (before the closed checks, so it is
                        // never stranded behind a "closed" error).
                        // SAFETY: the queue was checked as non-empty under the
                        // lock
                        let v = unsafe {
                            internal.queue.pop_front().unwrap_unchecked()
                        };
                        drop(internal);
                        this.sig.set_state_relaxed(FutureState::Done);
                        return Poll::Ready(Ok(v));
                    }
                    if let Some(t) = internal.next_send() {
                        drop(internal);
                        this.sig.set_state_relaxed(FutureState::Done);
                        return Poll::Ready(Ok(unsafe { t.recv() }));
                    }
                    if unlikely(internal.send_count == 0) {
                        this.sig.set_state_relaxed(FutureState::Done);
                        return Poll::Ready(Err(ReceiveError()));
                    }
                    this.sig.set_state(FutureState::Pending);
                    // SAFETY: waker is NOOP and not shared yet, it is safe to
                    // init it here
                    unsafe {
                        this.sig.update_waker(cx.waker());
                    }
                    // no active waiter so push to the queue
                    internal.push_signal(this.sig.dynamic_ptr());
                    drop(internal);
                    Poll::Pending
                }
                FutureState::Success => {
                    this.sig.set_state_relaxed(FutureState::Done);
                    // SAFETY: data is received and safe to read
                    Poll::Ready(Ok(unsafe { this.sig.assume_init() }))
                }
                FutureState::Pending => {
                    let waker = cx.waker();
                    // SAFETY: signal waker is valid as we inited it in future
                    // pending state
                    if unsafe { !this.sig.will_wake(waker) } {
                        // the Waker is changed and we need to update waker in
                        // the waiting list
                        let internal = acquire_internal(this.internal);
                        if internal.recv_signal_exists(this.sig.as_tagged_ptr())
                        {
                            // SAFETY: signal is not shared with other thread
                            // yet so it's safe to
                            // update waker locally
                            unsafe {
                                this.sig.update_waker(waker);
                            }
                            drop(internal);
                            Poll::Pending
                        } else {
                            drop(internal);
                            // The signal was already popped from the wait list
                            // by a sender, so it is
                            // no longer safe to update the waker.
                            // The sender is committed to delivering (or
                            // terminating) the
                            // signal, so wait synchronously for the result. The
                            // state must NOT be set
                            // to Done before waiting: Done is greater than
                            // LOCKED_STARVATION, which would make blocking_wait
                            // return
                            // false immediately and report a spurious error.
                            let delivered = this.sig.blocking_wait();
                            this.sig.set_state_relaxed(FutureState::Done);
                            if delivered {
                                // SAFETY: the sender wrote the data, it is safe
                                // to read
                                Poll::Ready(Ok(unsafe {
                                    this.sig.assume_init()
                                }))
                            } else {
                                Poll::Ready(Err(ReceiveError()))
                            }
                        }
                    } else {
                        Poll::Pending
                    }
                }
                FutureState::Failure => {
                    mark_branch_unlikely();
                    this.sig.set_state_relaxed(FutureState::Done);
                    Poll::Ready(Err(ReceiveError()))
                }
                FutureState::Done => {
                    mark_branch_unlikely();
                    if this.is_stream {
                        this.sig.set_state_relaxed(FutureState::Unregistered);
                        continue;
                    }
                    panic!("polled after result is already returned")
                }
            };
        }
    }
}

impl<T> FusedFuture for ReceiveFuture<'_, T> {
    #[inline(always)]
    fn is_terminated(&self) -> bool {
        self.sig.state().is_done()
    }
}

/// ReceiveStream is a stream for receiving objects from a channel
/// asynchronously.
pub struct ReceiveStream<'a, T: 'a> {
    future: Pin<Box<ReceiveFuture<'a, T>>>,
    terminated: bool,
    receiver: &'a AsyncReceiver<T>,
}

impl<T> Debug for ReceiveStream<'_, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "ReceiveStream {{ .. }}")
    }
}

impl<T> Stream for ReceiveStream<'_, T> {
    type Item = T;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        if unlikely(self.terminated) {
            return Poll::Ready(None);
        }
        // SAFETY: future is pinned as stream is pinned to a location too
        match self.future.as_mut().poll(cx) {
            Poll::Ready(res) => match res {
                Ok(d) => Poll::Ready(Some(d)),
                Err(_) => {
                    mark_branch_unlikely();
                    self.terminated = true;
                    Poll::Ready(None)
                }
            },
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<T> FusedStream for ReceiveStream<'_, T> {
    fn is_terminated(&self) -> bool {
        if self.terminated {
            return true;
        }
        match self.future.sig.state() {
            // The receive of the stream is registered in the waitlist or
            // already completed by a sender: the next poll resolves it,
            // possibly with a message that was delivered right before the
            // channel got terminated, so the stream must still be polled.
            FutureState::Pending | FutureState::Success => false,
            _ => self.receiver.is_terminated(),
        }
    }
}

impl<'a, T> ReceiveStream<'a, T> {
    pub(crate) fn new_borrowed(receiver: &'a AsyncReceiver<T>) -> Self {
        let mut future = receiver.recv();
        future.is_stream = true;
        ReceiveStream {
            future: Box::pin(future),
            terminated: false,
            receiver,
        }
    }
}

/// DrainIntoFuture is a future for receiving a batch of messages from a
/// channel asynchronously. It resolves once at least one message has been
/// drained into the provided vector and yields the number of received
/// messages.
#[must_use = "futures do nothing unless you .await or poll them"]
pub struct DrainIntoFuture<'a, 'b, T> {
    internal: &'a Internal<T>,
    sig: AsyncSignal<T>,
    vec: &'b mut Vec<T>,
    _pinned: PhantomPinned,
}

impl<T> Debug for DrainIntoFuture<'_, '_, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "DrainIntoFuture {{ .. }}")
    }
}

impl<'a, 'b, T> DrainIntoFuture<'a, 'b, T> {
    #[inline(always)]
    pub(crate) fn new_ref(
        internal: &'a Internal<T>,
        vec: &'b mut Vec<T>,
    ) -> Self {
        Self {
            internal,
            sig: AsyncSignal::new_recv(),
            vec,
            _pinned: PhantomPinned,
        }
    }

    /// Drains the queue and the waiting senders into the vector, completing
    /// the detached senders after releasing the channel lock, and returns
    /// how many messages were appended.
    #[inline(always)]
    fn drain_available(&mut self) -> usize {
        let mut internal = acquire_internal(self.internal);
        // Reserve before the senders are detached: a reserve that panics
        // on a capacity overflow leaves them in the waitlist, detached
        // they would wait forever.
        let available = internal.queue.len() + internal.waiting_sends();
        self.vec.reserve(available);
        let senders = internal.take_sends();
        self.vec.extend(internal.queue.drain(..));
        drop(internal);
        for p in senders {
            // SAFETY: it's safe to receive from owned signal once
            unsafe { self.vec.push(p.recv()) }
        }
        available
    }
}

impl<T> Drop for DrainIntoFuture<'_, '_, T> {
    fn drop(&mut self) {
        let state = self.sig.state();
        if unlikely(!state.is_done()) {
            // try to cancel the signal if we are still waiting
            if state.is_pending()
                && acquire_internal(self.internal)
                    .cancel_recv_signal(self.sig.as_tagged_ptr())
            {
                // signal canceled
                return;
            }
            // we failed to cancel the signal, either it is unregistered or
            // a sender got signal ownership, wait for the sender to finish
            // and preserve the delivered message in the caller's vector
            if !state.is_unregistered() && self.sig.blocking_wait() {
                // SAFETY: the sender wrote the data and this future is its
                // only owner, it is not moved out anywhere else
                self.vec.push(unsafe { self.sig.assume_init() });
            }
        }
    }
}

impl<T> Future for DrainIntoFuture<'_, '_, T> {
    type Output = Result<usize, ReceiveError>;

    #[inline(always)]
    fn poll(
        self: Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };

        match this.sig.state() {
            FutureState::Unregistered => {
                let mut internal = acquire_internal(this.internal);
                if unlikely(internal.recv_count == 0) {
                    drop(internal);
                    this.sig.set_state_relaxed(FutureState::Done);
                    return Poll::Ready(Err(ReceiveError()));
                }
                let available = internal.queue.len() + internal.waiting_sends();
                // Reserve before the senders are detached: a reserve that
                // panics on a capacity overflow leaves them in the
                // waitlist, detached they would wait forever.
                this.vec.reserve(available);
                // Take the waiting senders and complete them after
                // releasing the lock, so wake side effects never run inside
                // the critical section.
                let senders = internal.take_sends();
                if available > 0 {
                    this.vec.extend(internal.queue.drain(..));
                    drop(internal);
                    this.sig.set_state_relaxed(FutureState::Done);
                    for p in senders {
                        // SAFETY: it's safe to receive from owned signal
                        // once
                        unsafe { this.vec.push(p.recv()) }
                    }
                    return Poll::Ready(Ok(available));
                }
                if unlikely(internal.send_count == 0) {
                    this.sig.set_state_relaxed(FutureState::Done);
                    return Poll::Ready(Err(ReceiveError()));
                }
                this.sig.set_state(FutureState::Pending);
                // SAFETY: waker is NOOP and not shared yet, it is safe to
                // init it here
                unsafe {
                    this.sig.update_waker(cx.waker());
                }
                // take_sends observed an empty waitlist and flipped it to
                // the receive side, so pushing a receive signal here
                // upholds the waitlist invariant
                internal.push_signal(this.sig.dynamic_ptr());
                drop(internal);
                Poll::Pending
            }
            FutureState::Success => {
                // one message was delivered directly into the signal
                // SAFETY: data is received and safe to read
                this.vec.push(unsafe { this.sig.assume_init() });
                // batch whatever else arrived while waking up; the closed
                // checks are deliberately skipped as one message is already
                // owned and a closed channel simply yields nothing extra
                let extra = this.drain_available();
                this.sig.set_state_relaxed(FutureState::Done);
                Poll::Ready(Ok(1 + extra))
            }
            FutureState::Pending => {
                let waker = cx.waker();
                // SAFETY: signal waker is valid as we inited it in future
                // pending state
                if unsafe { !this.sig.will_wake(waker) } {
                    // the Waker is changed and we need to update waker in
                    // the waiting list
                    let internal = acquire_internal(this.internal);
                    if internal.recv_signal_exists(this.sig.as_tagged_ptr()) {
                        // SAFETY: signal is not shared with other thread
                        // yet so it's safe to update waker locally
                        unsafe {
                            this.sig.update_waker(waker);
                        }
                        drop(internal);
                        Poll::Pending
                    } else {
                        drop(internal);
                        // The signal was already popped from the wait list
                        // by a sender committed to delivering (or
                        // terminating) it, so wait synchronously for the
                        // result. The state must NOT be set to Done before
                        // waiting: Done is greater than LOCKED_STARVATION,
                        // which would make blocking_wait return false
                        // immediately and report a spurious error.
                        let delivered = this.sig.blocking_wait();
                        if delivered {
                            // SAFETY: the sender wrote the data, it is safe
                            // to read
                            this.vec.push(unsafe { this.sig.assume_init() });
                            let extra = this.drain_available();
                            this.sig.set_state_relaxed(FutureState::Done);
                            Poll::Ready(Ok(1 + extra))
                        } else {
                            this.sig.set_state_relaxed(FutureState::Done);
                            Poll::Ready(Err(ReceiveError()))
                        }
                    }
                } else {
                    Poll::Pending
                }
            }
            FutureState::Failure => {
                mark_branch_unlikely();
                this.sig.set_state_relaxed(FutureState::Done);
                Poll::Ready(Err(ReceiveError()))
            }
            FutureState::Done => {
                mark_branch_unlikely();
                panic!("polled after result is already returned")
            }
        }
    }
}

impl<T> FusedFuture for DrainIntoFuture<'_, '_, T> {
    #[inline(always)]
    fn is_terminated(&self) -> bool {
        self.sig.state().is_done()
    }
}

/// SendManyFuture is a future for sending multiple objects to a channel
/// asynchronously. It must be polled to complete the send operation.
#[must_use = "futures do nothing unless you .await or poll them"]
#[derive(Debug)]
pub struct SendManyFuture<'a, 'b, T> {
    internal: &'a Internal<T>,
    // This is a UnsafeCell, because it can be shared in WaitQueue of the
    // channel. Deliberately core's UnsafeCell rather than the loom-aware
    // facade: it is only ever accessed through `&mut self` by the owning
    // task, while the cross-thread traffic happens on the inner
    // AsyncSignal, which is loom-instrumented.
    fut: UnsafeCell<SendFuture<'a, T>>,
    // Elements that we are writing to the channel
    elements: &'b mut std::collections::VecDeque<T>,
    // Future is finished and no longer should be polled
    finished: bool,
    // If set we are in wait queue and fut shall not be used as mutable
    in_wait_queue: bool,
    _pinned: PhantomPinned,
}

impl<'a, 'b, T> SendManyFuture<'a, 'b, T> {
    #[inline(always)]
    pub(crate) fn new(
        internal: &'a Internal<T>,
        elements: &'b mut std::collections::VecDeque<T>,
    ) -> Self {
        SendManyFuture {
            internal,
            fut: UnsafeCell::new(SendFuture::new_finished(internal)),
            elements,
            finished: false,
            in_wait_queue: false,
            _pinned: PhantomPinned,
        }
    }
}

impl<T> Drop for SendManyFuture<'_, '_, T> {
    fn drop(&mut self) {
        // An element is held by the inner future only while it sits in the
        // wait queue; outside of that all pending elements live in
        // `elements` and are simply left with the caller.
        if !self.in_wait_queue {
            return;
        }
        let fut = self.fut.get_mut();
        let state = fut.sig.state();
        if state.is_done() {
            return;
        }
        // in_wait_queue implies the signal was registered (reset_send stores
        // Pending before push_signal), so the state here is Pending, Success
        // or Failure. Reclaim the in-flight element back into the caller's
        // deque instead of destroying it, so cancellation leaves every
        // unsent element in `elements`.
        let reclaim = if state.is_pending()
            && acquire_internal(self.internal)
                .cancel_send_signal(fut.sig.as_tagged_ptr())
        {
            // cancelled in time, the element never moved
            true
        } else {
            // A receiver popped the signal and is committed to consuming
            // (or terminating) it; wait for the outcome. On termination the
            // element failed to move and is reclaimed.
            !fut.sig.blocking_wait()
        };
        // mark the inner future finished so its own drop does not touch the
        // delivered (or moved out below) element again
        fut.sig.set_state_relaxed(FutureState::Done);
        if reclaim {
            // SAFETY: the element failed to move to a receiver and this
            // future is its only owner
            self.elements.push_front(unsafe { fut.sig.assume_init() });
        }
    }
}

impl<'a, 'b, T> Future for SendManyFuture<'a, 'b, T> {
    type Output = Result<(), SendError<T>>;

    #[inline(always)]
    fn poll(
        self: Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };

        loop {
            if unlikely(this.finished) {
                panic!("polled after completion");
            }

            if this.in_wait_queue {
                // SAFETY: this is pinned therefore it's safe to create a pinned
                // reference
                let fut = unsafe { Pin::new_unchecked(this.fut.get_mut()) };

                match fut.poll(cx) {
                    Poll::Ready(res) => {
                        if res.is_err() || this.elements.is_empty() {
                            this.finished = true;
                            return Poll::Ready(res);
                        }
                    }
                    Poll::Pending => return Poll::Pending,
                }
                this.in_wait_queue = false;
            }

            // If there is nothing to send we are done.
            if unlikely(this.elements.is_empty()) {
                this.finished = true;
                return Poll::Ready(Ok(()));
            }

            // Channel capacity
            let cap = this.internal.capacity();

            // Acquire a mutable reference to the internal state.
            let mut internal = acquire_internal(this.internal);

            // Channel is closed from the other side
            if unlikely(internal.recv_count == 0) {
                // Return the first element that could not be sent.
                let first = this.elements.pop_front().unwrap();
                drop(internal);
                this.finished = true;
                return Poll::Ready(Err(SendError(first)));
            }

            // -----------------------------------------------------------------
            // 1) Deliver directly to waiting receivers, completing them after
            //    releasing the lock so wake side effects never run inside the
            //    critical section.
            // -----------------------------------------------------------------
            let receivers = internal.take_recvs(this.elements.len());
            if !receivers.is_empty() {
                drop(internal);
                for waiter in receivers {
                    let v = this.elements.pop_front().unwrap();
                    // SAFETY: it is safe to send an owned waiter once
                    unsafe {
                        waiter.send(v);
                    }
                }
                if unlikely(this.elements.is_empty()) {
                    // No more elements to send.
                    this.finished = true;
                    return Poll::Ready(Ok(()));
                }
                // More elements remain; re-acquire the lock and continue.
                continue;
            }

            // -----------------------------------------------------------------
            // 2) Fill the channel’s queue (if it has a bounded/unbounded
            //    capacity).
            // -----------------------------------------------------------------
            if cap > 0 {
                internal.enqueue_from(this.elements, cap);
            }

            // -----------------------------------------------------------------
            // 3) If there are still elements, send the next one via a signal
            // -----------------------------------------------------------------
            if let Some(v) = this.elements.pop_front() {
                // SAFETY: we checked above and we are not in any wait queue as
                // we are not registered in the queue yet.
                unsafe {
                    this.fut.get_mut().sig.reset_send(v);
                    // Register the waker before sharing the signal, so the
                    // wakeup cannot be lost and the poll of the inner future
                    // below does not have to re-lock the channel to fix a
                    // stale waker up.
                    if !this.fut.get_mut().sig.will_wake(cx.waker()) {
                        this.fut.get_mut().sig.update_waker(cx.waker());
                    }
                }
                // take_recvs already flipped the waitlist over to the send
                // side, pushing a send signal while recv_blocking is set
                // would corrupt the waitlist
                debug_assert!(!internal.recv_blocking);
                // This is pinned therefore this.fut is also pinned.
                internal.push_signal(this.fut.get_mut().sig.dynamic_ptr());

                this.in_wait_queue = true;
                drop(internal);
                // go poll the future to register the waker or return early if
                // message already arrived
                continue;
            } else {
                // No more elements left.
                this.finished = true;
                return Poll::Ready(Ok(()));
            }
        }
    }
}

impl<T> FusedFuture for SendManyFuture<'_, '_, T> {
    #[inline(always)]
    fn is_terminated(&self) -> bool {
        self.finished
    }
}
