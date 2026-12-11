#[cfg(all(not(feature = "std-mutex"), not(loom)))]
use crate::mutex::{Mutex, MutexGuard};
use crate::signal::DynamicSignal;
extern crate alloc;
use alloc::collections::VecDeque;
use core::{
    fmt::Debug,
    panic::{RefUnwindSafe, UnwindSafe},
};
#[cfg(all(feature = "std-mutex", not(loom)))]
use std::sync::{Mutex, MutexGuard};

use branches::unlikely;
use cacheguard::CacheGuard;
// Loom's model-checked mutex replaces both mutex flavors under `--cfg
// loom`; the kanal RawMutexLock itself is model-checked separately in
// src/mutex.rs.
#[cfg(loom)]
use loom::sync::{Mutex, MutexGuard};

pub(crate) struct Internal<T> {
    // The cache guard to keep internal pointer in cache, it works with both
    // std mutex and mutex.rs
    _guard: CacheGuard<()>,
    /// The internal channel object
    internal: *mut (Mutex<ChannelInternal<T>>, usize),
}

impl<T> Debug for Internal<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Internal").finish()
    }
}

// Mutex is sync and send, so we can send it across threads
unsafe impl<T: Send> Send for Internal<T> {}
// T: Send is required: a shared &Sender/&Receiver moves T values across
// threads, so an unbounded Sync impl would let !Send types (e.g. Rc) cross
// thread boundaries through safe code.
unsafe impl<T: Send> Sync for Internal<T> {}
// A caught panic does not leave a broken channel behind: no code of `T`
// runs while the channel lock is held (messages are only moved under it and
// dropped after it is released), and unwinding releases the lock without
// poisoning it (acquire_internal ignores the poison flag of the std mutex).
impl<T> UnwindSafe for Internal<T> {}
impl<T> RefUnwindSafe for Internal<T> {}

impl<T> Internal<T> {
    #[inline(always)]
    pub(crate) unsafe fn drop(&self) {
        let _ = Box::from_raw(self.internal);
    }
    /// Returns a channel internal whose queue opens with room for
    /// `initial_capacity` messages and holds at most `capacity` of them.
    /// The queue buffer grows on demand between the two, see
    /// [`ChannelInternal::enqueue`]. A `capacity` of `usize::MAX` acts like
    /// there is no limit.
    #[inline(always)]
    pub(crate) fn new(initial_capacity: usize, capacity: usize) -> Internal<T> {
        debug_assert!(initial_capacity <= capacity);
        let wait_list_size = if capacity == 0 { 8 } else { 4 };
        let ret = ChannelInternal {
            queue: VecDeque::with_capacity(initial_capacity),
            recv_blocking: false,
            wait_list: VecDeque::with_capacity(wait_list_size),
            recv_count: 1,
            send_count: 1,
            // always has the default one sender and one receiver
            ref_count: 2,
        };

        Internal {
            _guard: CacheGuard::new(()),
            internal: Box::into_raw(Box::new((Mutex::new(ret), capacity))),
        }
    }

    #[inline(always)]
    pub(crate) fn capacity(&self) -> usize {
        // SAFETY: capacity is stored alongside the internal mutex as a read
        // only data
        unsafe { (*self.internal).1 }
    }

    /// Returns whether both handles point to the same channel.
    #[inline(always)]
    pub(crate) fn same_channel(&self, other: &Internal<T>) -> bool {
        core::ptr::eq(self.internal, other.internal)
    }

    #[inline(always)]
    pub(crate) fn clone_recv(&self) -> Internal<T> {
        acquire_internal(self).inc_ref_count(false);
        Internal {
            _guard: CacheGuard::new(()),
            internal: self.internal,
        }
    }

    #[inline(always)]
    pub(crate) fn drop_recv(&mut self) {
        let mut internal = acquire_internal(self);
        let (is_last, cleanup) = internal.dec_ref_count(false);
        drop(internal);
        if let Some(cleanup) = cleanup {
            cleanup.run();
        }
        if unlikely(is_last) {
            unsafe { self.drop() }
        }
    }

    #[inline(always)]
    pub(crate) fn clone_send(&self) -> Internal<T> {
        acquire_internal(self).inc_ref_count(true);
        Internal {
            _guard: CacheGuard::new(()),
            internal: self.internal,
        }
    }

    #[inline(always)]
    pub(crate) fn drop_send(&mut self) {
        let mut internal = acquire_internal(self);
        let (is_last, cleanup) = internal.dec_ref_count(true);
        drop(internal);
        if let Some(cleanup) = cleanup {
            cleanup.run();
        }
        if unlikely(is_last) {
            unsafe { self.drop() }
        }
    }

    #[inline(always)]
    pub(crate) fn clone_unchecked(&self) -> Internal<T> {
        Internal {
            _guard: CacheGuard::new(()),
            internal: self.internal,
        }
    }
}

impl<T> core::ops::Deref for Internal<T> {
    type Target = Mutex<ChannelInternal<T>>;
    fn deref(&self) -> &Self::Target {
        unsafe { &(*self.internal).0 }
    }
}

/// Acquire mutex guard on channel internal for use in channel operations
#[inline(always)]
pub(crate) fn acquire_internal<T>(
    internal: &'_ Internal<T>,
) -> MutexGuard<'_, ChannelInternal<T>> {
    #[cfg(all(not(feature = "std-mutex"), not(loom)))]
    return internal.lock();
    #[cfg(any(feature = "std-mutex", loom))]
    internal.lock().unwrap_or_else(|err| err.into_inner())
}

/// Tries to acquire mutex guard on channel internal for use in channel
/// operations
#[inline(always)]
pub(crate) fn try_acquire_internal<T>(
    internal: &'_ Internal<T>,
) -> Option<MutexGuard<'_, ChannelInternal<T>>> {
    #[cfg(all(not(feature = "std-mutex"), not(loom)))]
    return internal.try_lock();
    #[cfg(any(feature = "std-mutex", loom))]
    internal.try_lock().ok()
}

/// Internal of the channel that holds queues, waitlists, and general state of
/// the channel, it's shared among senders and receivers with an atomic
/// counter and a mutex
pub(crate) struct ChannelInternal<T> {
    // KEEP THE ORDER
    /// Channel queue to save buffered objects
    pub(crate) queue: VecDeque<T>,
    /// It's true if the signals in the waiting list are recv signals
    pub(crate) recv_blocking: bool,
    /// Receive and Send waitlist for when the channel queue is empty or zero
    /// capacity for recv or full for send.
    pub(crate) wait_list: VecDeque<DynamicSignal<T>>,
    /// Count of alive receivers
    pub(crate) recv_count: u32,
    /// Count of alive senders
    pub(crate) send_count: u32,
    /// Reference counter for the alive instances of the channel
    pub(crate) ref_count: usize,
}

/// Termination work detached from the channel while its lock was held; the
/// caller must `run` it after releasing the lock so that unpark/wake side
/// effects and drops of queued user data never execute inside the critical
/// section.
pub(crate) struct Cleanup<T> {
    wait_list: VecDeque<DynamicSignal<T>>,
    queue: VecDeque<T>,
}

impl<T> Cleanup<T> {
    /// Terminates the detached signals and drops the detached queue. Must be
    /// called without holding the channel lock.
    pub(crate) fn run(self) {
        for t in self.wait_list.iter() {
            // SAFETY: the signals were detached from the waitlist under the
            // lock, their owners can no longer cancel them, and this side
            // terminates each of them exactly once.
            unsafe { t.terminate() }
        }
        drop(self.queue);
    }
}

/// Receives the message of every detached send signal and drops it, which
/// completes the send operation of each waiting sender.
///
/// A message that panics on drop does not leave the senders after it
/// waiting forever: they are completed while the panic unwinds.
pub(crate) fn discard_sends<T>(senders: VecDeque<DynamicSignal<T>>) {
    struct Remaining<T>(VecDeque<DynamicSignal<T>>);
    impl<T> Remaining<T> {
        fn complete(&mut self) {
            while let Some(p) = self.0.pop_front() {
                // SAFETY: the signals were detached from the waitlist under
                // the lock, their owners can no longer cancel them, and
                // this side receives from each of them exactly once.
                drop(unsafe { p.recv() });
            }
        }
    }
    impl<T> Drop for Remaining<T> {
        fn drop(&mut self) {
            self.complete();
        }
    }
    Remaining(senders).complete();
}

/// Smallest buffer a growing queue allocates, so a queue that opens without
/// any slot does not reallocate on each of its first messages.
const MIN_QUEUE_GROWTH: usize = 4;

impl<T> ChannelInternal<T> {
    /// Appends a message to the channel queue, growing the queue buffer
    /// first when it has no free slot left. The caller must hold a queue
    /// shorter than the channel capacity `cap`.
    ///
    /// Channels created with their whole buffer never take the growth path;
    /// lazy and unbounded channels double their buffer here, lazy ones
    /// without ever allocating more than `cap` slots.
    #[inline(always)]
    pub(crate) fn enqueue(&mut self, data: T, cap: usize) {
        debug_assert!(self.queue.len() < cap);
        if unlikely(self.queue.len() == self.queue.capacity()) {
            self.grow_queue(self.queue.len() + 1, cap);
        }
        self.queue.push_back(data);
    }

    /// Moves messages from the front of `elements` to the channel queue
    /// until the queue holds `cap` messages or `elements` is empty, growing
    /// the queue buffer at most once.
    #[inline(always)]
    pub(crate) fn enqueue_from(
        &mut self,
        elements: &mut VecDeque<T>,
        cap: usize,
    ) {
        let len = self.queue.len();
        let count = cap.saturating_sub(len).min(elements.len());
        if unlikely(len + count > self.queue.capacity()) {
            self.grow_queue(len + count, cap);
        }
        self.queue.extend(elements.drain(..count));
    }

    /// Puts a message back at the front of the channel queue. This is the
    /// only way the queue can hold more than `cap` messages: the message
    /// was already delivered, so it is kept even when the queue is full.
    #[cfg(feature = "async")]
    #[cold]
    pub(crate) fn requeue_front(&mut self, data: T, cap: usize) {
        if self.queue.len() == self.queue.capacity() {
            self.grow_queue(self.queue.len() + 1, cap);
        }
        self.queue.push_front(data);
    }

    /// Grows the queue buffer to hold at least `required` messages. The
    /// buffer doubles, but never past the channel capacity `cap`: once the
    /// buffer reached it, only a re-queued message can ask for more, and it
    /// gets exactly the slot it needs instead of a second buffer worth of
    /// memory.
    #[cold]
    #[inline(never)]
    fn grow_queue(&mut self, required: usize, cap: usize) {
        let target = self
            .queue
            .capacity()
            .saturating_mul(2)
            .max(MIN_QUEUE_GROWTH)
            .min(cap)
            .max(required);
        self.queue.reserve_exact(target - self.queue.len());
    }

    /// Detaches all waiting signals and optionally the queued data for
    /// termination, so the caller can terminate/drop them after releasing
    /// the channel lock.
    #[cold]
    pub(crate) fn detach_cleanup(&mut self, take_queue: bool) -> Cleanup<T> {
        Cleanup {
            wait_list: core::mem::take(&mut self.wait_list),
            queue: if take_queue {
                core::mem::take(&mut self.queue)
            } else {
                VecDeque::new()
            },
        }
    }

    /// Returns next signal for sender from the waitlist
    #[inline(always)]
    pub(crate) fn next_send(&mut self) -> Option<DynamicSignal<T>> {
        if self.recv_blocking {
            return None;
        }
        match self.wait_list.pop_front() {
            Some(sig) => Some(sig),
            None => {
                self.recv_blocking = true;
                None
            }
        }
    }

    /// Removes up to `max` waiting receive signals from the waitlist and
    /// returns them. The caller owns the returned signals and must complete
    /// every one of them; completing them after releasing the channel lock
    /// is safe because detached signals can no longer be canceled. Like
    /// [`Self::next_recv`], an exhausted waitlist lazily flips over to the
    /// send side.
    #[inline(always)]
    pub(crate) fn take_recvs(
        &mut self,
        max: usize,
    ) -> VecDeque<DynamicSignal<T>> {
        if !self.recv_blocking {
            return VecDeque::new();
        }
        if self.wait_list.is_empty() {
            self.recv_blocking = false;
            return VecDeque::new();
        }
        if max >= self.wait_list.len() {
            core::mem::take(&mut self.wait_list)
        } else {
            let tail = self.wait_list.split_off(max);
            core::mem::replace(&mut self.wait_list, tail)
        }
    }

    /// Removes all waiting send signals from the waitlist and returns them.
    /// The caller owns the returned signals and must complete every one of
    /// them; completing them after releasing the channel lock is safe
    /// because detached signals can no longer be canceled. Like
    /// [`Self::next_send`], an exhausted waitlist lazily flips over to the
    /// receive side.
    #[inline(always)]
    pub(crate) fn take_sends(&mut self) -> VecDeque<DynamicSignal<T>> {
        if self.recv_blocking {
            return VecDeque::new();
        }
        if self.wait_list.is_empty() {
            self.recv_blocking = true;
            return VecDeque::new();
        }
        core::mem::take(&mut self.wait_list)
    }

    /// Returns the count of send signals in the waitlist, which is the
    /// count of signals the next [`Self::take_sends`] returns.
    #[inline(always)]
    pub(crate) fn waiting_sends(&self) -> usize {
        if self.recv_blocking {
            0
        } else {
            self.wait_list.len()
        }
    }

    /// Adds new sender/receiver signal to the waitlist
    #[inline(always)]
    pub(crate) fn push_signal(&mut self, s: DynamicSignal<T>) {
        self.wait_list.push_back(s);
    }

    /// Returns the next signal for the receiver in the waitlist
    #[inline(always)]
    pub(crate) fn next_recv(&mut self) -> Option<DynamicSignal<T>> {
        if !self.recv_blocking {
            return None;
        }
        match self.wait_list.pop_front() {
            Some(sig) => Some(sig),
            None => {
                self.recv_blocking = false;
                None
            }
        }
    }

    /// Tries to remove the send signal from the waitlist, returns true if the
    /// operation was successful
    pub(crate) fn cancel_send_signal(&mut self, sig: *const ()) -> bool {
        if !self.recv_blocking {
            for (i, send) in self.wait_list.iter().enumerate() {
                if send.eq_ptr(sig) {
                    // SAFETY: it's safe to cancel owned signal once, we are
                    // sure that index is valid
                    unsafe {
                        self.wait_list.remove(i).unwrap_unchecked().cancel();
                    }
                    return true;
                }
            }
        }
        false
    }

    /// Tries to remove the received signal from the waitlist, returns true if
    /// the operation was successful
    pub(crate) fn cancel_recv_signal(&mut self, sig: *const ()) -> bool {
        if self.recv_blocking {
            for (i, recv) in self.wait_list.iter().enumerate() {
                if recv.eq_ptr(sig) {
                    // SAFETY: it's safe to cancel owned signal once, we are
                    // sure that index is valid
                    unsafe {
                        self.wait_list.remove(i).unwrap_unchecked().cancel();
                    }
                    return true;
                }
            }
        }
        false
    }

    /// checks if send signal exists in wait list
    #[cfg(feature = "async")]
    pub(crate) fn send_signal_exists(&self, sig: *const ()) -> bool {
        if !self.recv_blocking {
            for signal in self.wait_list.iter() {
                if signal.eq_ptr(sig) {
                    return true;
                }
            }
        }
        false
    }

    /// checks if receive signal exists in wait list
    #[cfg(feature = "async")]
    pub(crate) fn recv_signal_exists(&self, sig: *const ()) -> bool {
        if self.recv_blocking {
            for signal in self.wait_list.iter() {
                if signal.eq_ptr(sig) {
                    return true;
                }
            }
        }
        false
    }

    /// Increases ref count for sender or receiver
    #[inline(always)]
    pub(crate) fn inc_ref_count(&mut self, is_sender: bool) {
        if is_sender {
            if self.send_count > 0 {
                self.send_count = self
                    .send_count
                    .checked_add(1)
                    .expect("channel sender count overflow");
            }
        } else if self.recv_count > 0 {
            self.recv_count = self
                .recv_count
                .checked_add(1)
                .expect("channel receiver count overflow");
        }
        self.ref_count += 1;
    }

    /// Decreases ref count for sender or receiver, returning whether this
    /// was the last instance of the channel alongside any cleanup that must
    /// run after the channel lock is released.
    #[inline(always)]
    pub(crate) fn dec_ref_count(
        &mut self,
        is_sender: bool,
    ) -> (bool, Option<Cleanup<T>>) {
        let mut cleanup = None;
        if is_sender {
            if self.send_count > 0 {
                self.send_count -= 1;
                if self.send_count == 0 && self.recv_count != 0 {
                    cleanup = Some(self.detach_cleanup(false));
                }
            }
        } else if self.recv_count > 0 {
            self.recv_count -= 1;
            if self.recv_count == 0 {
                cleanup = Some(self.detach_cleanup(true));
            }
        }
        self.ref_count -= 1;
        (self.ref_count == 0, cleanup)
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::acquire_internal;
    use crate::{bounded, bounded_lazy, unbounded, Sender};

    /// Count of slots the queue buffer of the channel has allocated.
    fn allocated<T>(s: &Sender<T>) -> usize {
        acquire_internal(&s.internal).queue.capacity()
    }

    /// Address of the queue buffer of the channel, valid for comparison
    /// while the queue is empty.
    fn buffer<T>(s: &Sender<T>) -> *const T {
        acquire_internal(&s.internal).queue.as_slices().0.as_ptr()
    }

    #[test]
    fn clear_keeps_queue_buffer() {
        let (s, r) = bounded::<u64>(1000);
        let buf = buffer(&s);
        // An empty channel is left as it is
        r.clear().unwrap();
        assert_eq!((allocated(&s), buffer(&s)), (1000, buf));
        for i in 0..1000 {
            s.send(i).unwrap();
        }
        r.clear().unwrap();
        assert_eq!(r.len(), 0);
        assert_eq!((allocated(&s), buffer(&s)), (1000, buf));

        // A grown queue keeps the buffer it has grown to
        let (s, r) = unbounded::<u64>();
        for i in 0..1000 {
            s.send(i).unwrap();
        }
        let slots = allocated(&s);
        assert!(slots >= 1000);
        r.clear().unwrap();
        let buf = buffer(&s);
        assert_eq!(allocated(&s), slots);
        for i in 0..1000 {
            s.send(i).unwrap();
        }
        r.clear().unwrap();
        assert_eq!((allocated(&s), buffer(&s)), (slots, buf));

        // A lazy queue does not get more slots than it has grown to
        let (s, r) = bounded_lazy::<u64>(3, 20);
        for i in 0..5 {
            s.send(i).unwrap();
        }
        r.clear().unwrap();
        assert_eq!(allocated(&s), 6);
        for i in 0..20 {
            s.send(i).unwrap();
        }
        assert!(s.is_full());
        assert_eq!(allocated(&s), 20);
    }

    #[test]
    fn bounded_allocates_all_slots_at_construction() {
        let (s, _r) = bounded::<u64>(1000);
        assert_eq!(allocated(&s), 1000);
        for i in 0..1000 {
            s.send(i).unwrap();
        }
        assert_eq!(allocated(&s), 1000);
    }

    #[test]
    fn lazy_opens_with_initial_slots() {
        let (s, _r) = bounded_lazy::<[u8; 64]>(32, 10_000_000);
        assert_eq!(allocated(&s), 32);
        let (s, _r) = bounded_lazy::<[u8; 64]>(0, 10_000_000);
        assert_eq!(allocated(&s), 0);
        // an initial size above the upper bound is lowered to it
        let (s, _r) = bounded_lazy::<u64>(100, 8);
        assert_eq!(allocated(&s), 8);
    }

    #[test]
    fn lazy_doubles_and_stops_at_upper_bound() {
        let (s, _r) = bounded_lazy::<u64>(3, 20);
        let mut steps = vec![allocated(&s)];
        for i in 0..20 {
            s.try_send(i).unwrap();
            let slots = allocated(&s);
            if slots != *steps.last().unwrap() {
                steps.push(slots);
            }
        }
        // the last step is cut to the upper bound instead of doubling
        // past it
        assert_eq!(steps, [3, 6, 12, 20]);
        assert!(s.try_send(20).is_err());
        assert_eq!(allocated(&s), 20);
    }

    #[test]
    fn lazy_without_initial_slots_starts_small() {
        let (s, _r) = bounded_lazy::<u64>(0, 100);
        s.try_send(1).unwrap();
        assert_eq!(allocated(&s), 4);
        // never more slots than the upper bound, even for the first step
        let (s, _r) = bounded_lazy::<u64>(0, 2);
        s.try_send(1).unwrap();
        assert_eq!(allocated(&s), 2);
    }

    #[test]
    fn lazy_send_many_grows_once_to_what_it_needs() {
        let (s, r) = bounded_lazy::<u64>(2, 1000);
        let mut elements = (0..100).collect();
        s.send_many(&mut elements).unwrap();
        assert_eq!(allocated(&s), 100);
        // a batch bigger than the room left stops at the upper bound
        let (s2, _r2) = bounded_lazy::<u64>(2, 10);
        let mut elements: std::collections::VecDeque<u64> = (0..10).collect();
        s2.send_many(&mut elements).unwrap();
        assert_eq!(allocated(&s2), 10);
        for i in 0..100 {
            assert_eq!(r.recv().unwrap(), i);
        }
    }

    #[test]
    fn unbounded_keeps_doubling() {
        let (s, _r) = unbounded::<u64>();
        assert_eq!(allocated(&s), 32);
        for i in 0..33 {
            s.send(i).unwrap();
        }
        assert_eq!(allocated(&s), 64);
        for i in 0..32 {
            s.send(i).unwrap();
        }
        assert_eq!(allocated(&s), 128);
    }

    /// A message re-queued above the capacity of a full queue takes
    /// exactly one more slot instead of doubling the whole buffer.
    #[cfg(feature = "async")]
    #[test]
    fn requeue_above_capacity_takes_one_slot() {
        let (s, r) = bounded::<u64>(8);
        for i in 1..=8 {
            s.send(i).unwrap();
        }
        acquire_internal(&s.internal).requeue_front(0, 8);
        assert_eq!(allocated(&s), 9);
        assert_eq!(s.len(), 9);
        assert!(s.is_full());
        for i in 0..=8 {
            assert_eq!(r.recv().unwrap(), i);
        }
    }
}
