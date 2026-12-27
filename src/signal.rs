use core::mem::MaybeUninit;
#[cfg(not(loom))]
use core::time::Duration;
#[cfg(feature = "async")]
use core::{fmt::Debug, task::Waker};
use std::time::Instant;

#[cfg(not(loom))]
use branches::likely;
use branches::unlikely;
use cacheguard::CacheGuard;

#[cfg(not(loom))]
use crate::backoff;
#[cfg(not(loom))]
use crate::primitives::park_timeout;
#[cfg(all(loom, feature = "async"))]
use crate::primitives::yield_now;
use crate::{
    pointer::KanalPtr,
    primitives::{
        current_thread, fence, park, AtomicUsize, Ordering, Thread, UnsafeCell,
    },
};

const UNINIT: usize = 0;
const LOCKED: usize = UNINIT + 1;
const LOCKED_STARVATION: usize = UNINIT + 2;
const TERMINATED: usize = !0 - 1;
const UNLOCKED: usize = !0;
#[cfg(feature = "async")]
const DONE: usize = usize::MAX / 2;

#[inline(always)]
#[cfg(feature = "async")]
fn tag_pointer<T>(ptr: *const T) -> *const () {
    debug_assert!(
        (ptr.addr() & 1) == 0,
        "Tagging pointer failed due to target memory alignment"
    );
    ptr.map_addr(|addr| addr | 1).cast()
}

#[inline(always)]
#[cfg(feature = "async")]
fn untag_pointer<T>(ptr: *const ()) -> (*const T, bool) {
    let is_tagged = (ptr.addr() & 1) == 1;
    let untagged = ptr.map_addr(|addr| addr & !1).cast::<T>();
    (untagged, is_tagged)
}

/// Deferred wakeup of a signal counterpart. Produced by the `*_deferred`
/// signal operations while the channel lock is held; must be consumed with
/// [`DeferredNotify::notify`] after the lock is released, otherwise a parked
/// or suspended counterpart may never wake.
#[must_use = "dropping this without calling notify may leave the counterpart parked forever"]
pub(crate) enum DeferredNotify {
    None,
    Unpark(Thread),
    #[cfg(feature = "async")]
    Wake(Waker),
}

impl DeferredNotify {
    /// Performs the deferred unpark/wake.
    #[inline(always)]
    pub(crate) fn notify(self) {
        match self {
            DeferredNotify::None => (),
            DeferredNotify::Unpark(thread) => thread.unpark(),
            #[cfg(feature = "async")]
            DeferredNotify::Wake(waker) => waker.wake(),
        }
    }
}

#[repr(C)]
pub(crate) struct DynamicSignal<T> {
    ptr: *const (),
    _marker: core::marker::PhantomData<T>,
}

enum PointerResult<T> {
    Sync(*const SyncSignal<T>),
    #[cfg(feature = "async")]
    Async(*const AsyncSignal<T>),
}

impl<T> DynamicSignal<T> {
    #[cfg(feature = "async")]
    pub(crate) fn new_async(ptr: *const AsyncSignal<T>) -> Self {
        Self {
            ptr: tag_pointer(ptr as *const ()),
            _marker: core::marker::PhantomData,
        }
    }
    pub(crate) const fn new_sync(ptr: *const SyncSignal<T>) -> Self {
        Self {
            ptr: ptr as *const (),
            _marker: core::marker::PhantomData,
        }
    }
    pub(crate) fn eq_ptr(&self, ptr: *const ()) -> bool {
        core::ptr::eq(self.ptr, ptr)
    }
    #[inline(always)]
    fn resolve(&self) -> PointerResult<T> {
        #[cfg(feature = "async")]
        {
            let (ptr, tagged) = untag_pointer(self.ptr);
            if tagged {
                PointerResult::Async(ptr)
            } else {
                PointerResult::Sync(ptr as *const SyncSignal<T>)
            }
        }
        #[cfg(not(feature = "async"))]
        {
            PointerResult::Sync(self.ptr as *const SyncSignal<T>)
        }
    }
    #[inline(always)]
    pub(crate) unsafe fn send(self, data: T) {
        match self.resolve() {
            PointerResult::Sync(ptr) => unsafe {
                SyncSignal::write_data(ptr, data);
            },
            #[cfg(feature = "async")]
            PointerResult::Async(ptr) => unsafe {
                AsyncSignal::write_data(ptr, data);
            },
        }
    }
    #[inline(always)]
    pub(crate) unsafe fn recv(self) -> T {
        let (data, notify) = self.recv_deferred();
        notify.notify();
        data
    }
    /// Receives the data but defers the counterpart's unpark/wake to the
    /// returned notifier, so callers holding the channel lock can release
    /// it before notifying.
    #[inline(always)]
    pub(crate) unsafe fn recv_deferred(self) -> (T, DeferredNotify) {
        match self.resolve() {
            PointerResult::Sync(ptr) => unsafe {
                SyncSignal::read_data_deferred(ptr)
            },
            #[cfg(feature = "async")]
            PointerResult::Async(ptr) => unsafe {
                AsyncSignal::read_data_deferred(ptr)
            },
        }
    }
    #[inline(always)]
    pub(crate) unsafe fn terminate(&self) {
        match self.resolve() {
            PointerResult::Sync(ptr) => unsafe {
                SyncSignal::terminate(ptr);
            },
            #[cfg(feature = "async")]
            PointerResult::Async(ptr) => unsafe {
                AsyncSignal::terminate(ptr);
            },
        }
    }
    #[inline(always)]
    pub(crate) unsafe fn cancel(&self) {
        match self.resolve() {
            PointerResult::Sync(ptr) => unsafe {
                SyncSignal::cancel(ptr);
            },
            #[cfg(feature = "async")]
            PointerResult::Async(ptr) => unsafe {
                AsyncSignal::cancel(ptr);
            },
        }
    }
}

struct SyncSignalInner<T> {
    state: AtomicUsize,
    ptr: KanalPtr<T>,
    thread: UnsafeCell<MaybeUninit<Thread>>,
    _pinned: core::marker::PhantomPinned,
}

// Keep state, ptr, and thread together in one cache line so a rendezvous
// handoff transfers a single line between cores, while CacheGuard isolates
// the signal from neighboring variables on the waiter's stack.
pub(crate) struct SyncSignal<T>(CacheGuard<SyncSignalInner<T>>);

impl<T> SyncSignal<T> {
    #[inline(always)]
    pub(crate) fn new(ptr: KanalPtr<T>) -> Self {
        Self(CacheGuard::new(SyncSignalInner {
            state: AtomicUsize::new(LOCKED),
            ptr,
            thread: UnsafeCell::new(MaybeUninit::uninit()),
            _pinned: core::marker::PhantomPinned,
        }))
    }
    pub(crate) fn dynamic_ptr(&self) -> DynamicSignal<T> {
        DynamicSignal::new_sync(self as *const SyncSignal<T>)
    }
    #[inline(always)]
    pub(crate) fn as_tagged_ptr(&self) -> *const () {
        self as *const Self as *const ()
    }
    #[cold]
    #[inline(never)]
    unsafe fn complete_starvation(
        this: *const Self,
        final_state: usize,
    ) -> Thread {
        let inner = &(*this).0;
        let thread = inner
            .thread
            .with_mut(|t| unsafe { (*t).assume_init_read() });
        inner.state.store(final_state, Ordering::Release);
        thread
    }
    #[inline(always)]
    pub(crate) unsafe fn write_data(this: *const Self, data: T) {
        let inner = &(*this).0;
        unsafe {
            inner.ptr.write(data);
        }
        if unlikely(
            inner
                .state
                .compare_exchange(
                    LOCKED,
                    UNLOCKED,
                    Ordering::Release,
                    Ordering::Acquire,
                )
                .is_err(),
        ) {
            unsafe { Self::complete_starvation(this, UNLOCKED) }.unpark();
        }
    }
    #[inline(always)]
    pub(crate) unsafe fn read_data_deferred(
        this: *const Self,
    ) -> (T, DeferredNotify) {
        let inner = &(*this).0;
        let r = inner.ptr.read();
        if unlikely(
            inner
                .state
                .compare_exchange(
                    LOCKED,
                    UNLOCKED,
                    Ordering::Release,
                    Ordering::Acquire,
                )
                .is_err(),
        ) {
            let thread = unsafe { Self::complete_starvation(this, UNLOCKED) };
            (r, DeferredNotify::Unpark(thread))
        } else {
            (r, DeferredNotify::None)
        }
    }
    pub(crate) fn is_terminated(&self) -> bool {
        self.0.state.load(Ordering::Acquire) == TERMINATED
    }
    pub(crate) unsafe fn assume_init(&self) -> T {
        self.0.ptr.read()
    }
    pub(crate) unsafe fn terminate(this: *const Self) {
        let inner = &(*this).0;
        if unlikely(
            inner
                .state
                .compare_exchange(
                    LOCKED,
                    TERMINATED,
                    Ordering::Release,
                    Ordering::Acquire,
                )
                .is_err(),
        ) {
            unsafe { Self::complete_starvation(this, TERMINATED) }.unpark();
        }
    }
    pub(crate) unsafe fn cancel(this: *const Self) {
        let inner = &(*this).0;
        if inner.state.load(Ordering::Relaxed) == LOCKED_STARVATION {
            inner
                .thread
                .with_mut(|t| unsafe { (*t).assume_init_drop() });
        }
    }
    #[cfg(not(loom))]
    #[inline(always)]
    pub(crate) fn wait(&self) -> bool {
        let v = self.0.state.load(Ordering::Relaxed);
        if likely(v > LOCKED_STARVATION) {
            fence(Ordering::Acquire);
            return v == UNLOCKED;
        }
        self.wait_slow()
    }
    #[cfg(not(loom))]
    #[inline(never)]
    fn wait_slow(&self) -> bool {
        let now = Instant::now();
        let spin_timeout =
            now.checked_add(Duration::from_micros(25)).unwrap_or(now);
        // 25 microseconds or 256 os yields, whichever happens first
        for _ in 0..4 {
            for _ in 0..64 {
                backoff::yield_os();
                let v = self.0.state.load(Ordering::Relaxed);
                if likely(v > LOCKED_STARVATION) {
                    fence(Ordering::Acquire);
                    return v == UNLOCKED;
                }
            }
            if unlikely(Instant::now() >= spin_timeout) {
                break;
            }
        }
        let v = self.0.state.load(Ordering::Relaxed);
        if likely(v > LOCKED_STARVATION) {
            fence(Ordering::Acquire);
            return v == UNLOCKED;
        }
        // The signal is already in the starvation state when this wait
        // follows an expired `wait_timeout` whose signal could not be
        // cancelled: a counterpart detached it from the waitlist and is
        // committed to completing it, reading or writing the owner's
        // stack on the way. Returning before it finishes would hand
        // that stack memory back while it is still in use, so park
        // until the counterpart is done; it observes the starvation
        // state and unparks this thread.
        if v == LOCKED {
            self.0
                .thread
                .with_mut(|t| unsafe { (*t).write(current_thread()) });
            if let Err(v) = self.0.state.compare_exchange(
                LOCKED,
                LOCKED_STARVATION,
                Ordering::Release,
                Ordering::Acquire,
            ) {
                self.0
                    .thread
                    .with_mut(|t| unsafe { (*t).assume_init_drop() });
                return v == UNLOCKED;
            }
        }
        loop {
            park();
            let v = self.0.state.load(Ordering::Relaxed);
            if likely(v > LOCKED_STARVATION) {
                fence(Ordering::Acquire);
                return v == UNLOCKED;
            }
        }
    }
    /// Loom variant of [`Self::wait`]: skips the timed spinning phase (loom
    /// does not model time and yields would only blow up the state space)
    /// and goes straight to the parking protocol, which is the part loom
    /// can meaningfully verify.
    #[cfg(loom)]
    pub(crate) fn wait(&self) -> bool {
        let v = self.0.state.load(Ordering::Relaxed);
        if v > LOCKED_STARVATION {
            fence(Ordering::Acquire);
            return v == UNLOCKED;
        }
        if v == LOCKED {
            self.0
                .thread
                .with_mut(|t| unsafe { (*t).write(current_thread()) });
            if let Err(v) = self.0.state.compare_exchange(
                LOCKED,
                LOCKED_STARVATION,
                Ordering::Release,
                Ordering::Acquire,
            ) {
                self.0
                    .thread
                    .with_mut(|t| unsafe { (*t).assume_init_drop() });
                return v == UNLOCKED;
            }
        }
        loop {
            park();
            let v = self.0.state.load(Ordering::Relaxed);
            if v > LOCKED_STARVATION {
                fence(Ordering::Acquire);
                return v == UNLOCKED;
            }
        }
    }
    /// Waits for the signal event in sync mode with a timeout
    #[cfg(not(loom))]
    pub(crate) fn wait_timeout(&self, until: Instant) -> bool {
        let v = self.0.state.load(Ordering::Relaxed);
        if likely(v > LOCKED_STARVATION) {
            fence(Ordering::Acquire);
            return v == UNLOCKED;
        }
        self.0
            .thread
            .with_mut(|t| unsafe { (*t).write(current_thread()) });
        match self.0.state.compare_exchange(
            LOCKED,
            LOCKED_STARVATION,
            Ordering::Release,
            Ordering::Acquire,
        ) {
            Ok(_) => loop {
                let v = self.0.state.load(Ordering::Relaxed);
                if likely(v > LOCKED_STARVATION) {
                    fence(Ordering::Acquire);
                    return v == UNLOCKED;
                }
                let now = Instant::now();
                if now >= until {
                    return self.0.state.load(Ordering::Acquire) == UNLOCKED;
                }
                park_timeout(until - now);
            },
            Err(v) => {
                self.0
                    .thread
                    .with_mut(|t| unsafe { (*t).assume_init_drop() });
                v == UNLOCKED
            }
        }
    }
    /// Loom variant of [`Self::wait_timeout`]: loom does not model time, so
    /// the timeout never fires and this waits like [`Self::wait`]. Loom
    /// models must not rely on the timeout-based APIs elapsing.
    #[cfg(loom)]
    pub(crate) fn wait_timeout(&self, _until: Instant) -> bool {
        self.wait()
    }
}

// Unlike SyncSignal, the state is deliberately not cache-line padded: the
// signal is embedded in every Send/Receive future, where padding would grow
// and over-align each containing future and task allocation, while both
// sides touch state, data and waker within a single handoff anyway.
#[cfg(feature = "async")]
pub(crate) struct AsyncSignal<T> {
    state: AtomicUsize,
    data: UnsafeCell<MaybeUninit<T>>,
    waker: UnsafeCell<Waker>,
    _pinned: core::marker::PhantomPinned,
}

#[cfg(feature = "async")]
impl<T> Debug for AsyncSignal<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        f.debug_struct("AsyncSignal")
            .field("state", &self.state.load(Ordering::Relaxed))
            .finish()
    }
}

#[cfg(feature = "async")]
const fn no_op_waker() -> Waker {
    use core::task::{RawWaker, RawWakerVTable, Waker};

    const unsafe fn clone(_: *const ()) -> RawWaker {
        raw_waker()
    }
    const unsafe fn wake(_: *const ()) {}
    const unsafe fn wake_by_ref(_: *const ()) {}
    const unsafe fn drop(_: *const ()) {}

    static VTABLE: RawWakerVTable =
        RawWakerVTable::new(clone, wake, wake_by_ref, drop);
    const unsafe fn raw_waker() -> RawWaker {
        RawWaker::new(core::ptr::null(), &VTABLE)
    }

    unsafe { Waker::from_raw(raw_waker()) }
}

#[cfg(feature = "async")]
use crate::future::FutureState;
#[cfg(feature = "async")]
impl<T> AsyncSignal<T> {
    #[inline(always)]
    pub(crate) fn new_recv() -> Self {
        Self {
            state: AtomicUsize::new(Self::state_to_usize(
                FutureState::Unregistered,
            )),
            data: UnsafeCell::new(MaybeUninit::uninit()),
            waker: UnsafeCell::new(no_op_waker()),
            _pinned: core::marker::PhantomPinned,
        }
    }

    #[inline(always)]
    pub(crate) fn new_send(data: T) -> Self {
        Self {
            state: AtomicUsize::new(Self::state_to_usize(
                FutureState::Unregistered,
            )),
            data: UnsafeCell::new(MaybeUninit::new(data)),
            waker: UnsafeCell::new(no_op_waker()),
            _pinned: core::marker::PhantomPinned,
        }
    }

    /// SAFETY: caller must guarantee this signal is already finished and is not
    /// shared in any wait queue
    pub(crate) unsafe fn reset_send(&mut self, data: T) {
        self.data.with_mut(|d| unsafe {
            (*d).write(data);
        });
        self.state.store(
            Self::state_to_usize(FutureState::Pending),
            Ordering::Release,
        );
    }

    #[inline(always)]
    pub(crate) fn new_send_finished() -> Self {
        Self {
            state: AtomicUsize::new(Self::state_to_usize(FutureState::Success)),
            data: UnsafeCell::new(MaybeUninit::uninit()),
            waker: UnsafeCell::new(no_op_waker()),
            _pinned: core::marker::PhantomPinned,
        }
    }

    #[inline(always)]
    const fn state_to_usize(state: FutureState) -> usize {
        match state {
            FutureState::Success => UNLOCKED,
            FutureState::Unregistered => UNINIT,
            FutureState::Pending => LOCKED,
            FutureState::Failure => TERMINATED,
            _ => DONE,
        }
    }

    #[inline(always)]
    const fn usize_to_state(val: usize) -> FutureState {
        match val {
            UNLOCKED => FutureState::Success,
            UNINIT => FutureState::Unregistered,
            LOCKED => FutureState::Pending,
            TERMINATED => FutureState::Failure,
            _ => FutureState::Done,
        }
    }

    #[inline(always)]
    pub(crate) fn state(&self) -> FutureState {
        Self::usize_to_state(self.state.load(Ordering::Acquire))
    }

    #[inline(always)]
    pub(crate) fn set_state(&self, state: FutureState) {
        self.state
            .store(Self::state_to_usize(state), Ordering::Release);
    }

    pub(crate) fn set_state_relaxed(&self, state: FutureState) {
        self.state
            .store(Self::state_to_usize(state), Ordering::Relaxed);
    }

    #[inline(always)]
    #[allow(unused)]
    pub(crate) fn compare_exchange_future_state(
        &self,
        current: FutureState,
        new: FutureState,
    ) -> Result<FutureState, FutureState> {
        match self.state.compare_exchange(
            Self::state_to_usize(current),
            Self::state_to_usize(new),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => Ok(new),
            Err(v) => Err(Self::usize_to_state(v)),
        }
    }
    #[inline(always)]
    pub(crate) fn dynamic_ptr(&self) -> DynamicSignal<T> {
        DynamicSignal::new_async(self as *const AsyncSignal<T>)
    }
    #[inline(always)]
    #[cfg(feature = "async")]
    pub(crate) fn as_tagged_ptr(&self) -> *const () {
        tag_pointer(self as *const Self as *const ())
    }

    #[inline(always)]
    pub(crate) unsafe fn will_wake(&self, waker: &Waker) -> bool {
        self.waker.with(|w| unsafe { (*w).will_wake(waker) })
    }
    // SAFETY: this function is only safe when owner of signal have exclusive
    // lock over channel,  this avoids another reader to clone the waker
    // while we are updating it.  this function should not be called if
    // signal is uninitialized or already shared.
    #[inline(always)]
    pub(crate) unsafe fn update_waker(&self, waker: &Waker) {
        self.waker.with_mut(|w| unsafe { *w = waker.clone() });
    }
    #[inline(always)]
    pub(crate) unsafe fn clone_waker(&self) -> Waker {
        self.waker.with(|w| unsafe { (*w).clone() })
    }
    #[inline(always)]
    pub(crate) unsafe fn write_data(this: *const Self, data: T) {
        let waker = (*this).clone_waker();
        (*this)
            .data
            .with_mut(|d| unsafe { d.write(MaybeUninit::new(data)) });
        (*this).state.store(UNLOCKED, Ordering::Release);
        waker.wake();
    }
    #[inline(always)]
    pub(crate) unsafe fn read_data_deferred(
        this: *const Self,
    ) -> (T, DeferredNotify) {
        let waker = (*this).clone_waker();
        let data = (*this).data.with(|d| unsafe { d.read().assume_init() });
        (*this).state.store(UNLOCKED, Ordering::Release);
        (data, DeferredNotify::Wake(waker))
    }

    // Drops waker without waking
    pub(crate) unsafe fn cancel(_this: *const Self) {}
    pub(crate) unsafe fn assume_init(&self) -> T {
        self.data.with(|d| unsafe { d.read().assume_init() })
    }
    pub(crate) unsafe fn terminate(this: *const Self) {
        let waker = (*this).clone_waker();
        (*this).state.store(TERMINATED, Ordering::Release);
        waker.wake();
    }
    #[inline(always)]
    pub(crate) unsafe fn drop_data(&mut self) {
        self.data.with_mut(|d| unsafe {
            (*d).as_mut_ptr().drop_in_place();
        });
    }
    #[cfg(not(loom))]
    #[inline(never)]
    #[cold]
    pub(crate) fn blocking_wait(&self) -> bool {
        let v = self.state.load(Ordering::Relaxed);
        if likely(v > LOCKED_STARVATION) {
            fence(Ordering::Acquire);
            return v == UNLOCKED;
        }

        for _ in 0..32 {
            backoff::yield_os();
            let v = self.state.load(Ordering::Relaxed);
            if likely(v > LOCKED_STARVATION) {
                fence(Ordering::Acquire);
                return v == UNLOCKED;
            }
        }

        // Usually this part will not happen but you can't be sure
        let mut sleep_time: u64 = 1 << 10;
        loop {
            backoff::sleep(Duration::from_nanos(sleep_time));
            let v = self.state.load(Ordering::Relaxed);
            if likely(v > LOCKED_STARVATION) {
                fence(Ordering::Acquire);
                return v == UNLOCKED;
            }
            // increase sleep_time gradually to 262 microseconds
            if sleep_time < (1 << 18) {
                sleep_time <<= 1;
            }
        }
    }
    /// Loom variant of [`Self::blocking_wait`]: a plain yield loop, as loom
    /// neither models time-based sleeping nor benefits from backoff.
    #[cfg(loom)]
    pub(crate) fn blocking_wait(&self) -> bool {
        loop {
            let v = self.state.load(Ordering::Relaxed);
            if v > LOCKED_STARVATION {
                fence(Ordering::Acquire);
                return v == UNLOCKED;
            }
            yield_now();
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use core::{mem::MaybeUninit, pin::pin, time::Duration};
    use std::time::Instant;

    use super::{DynamicSignal, SyncSignal};
    use crate::pointer::KanalPtr;

    /// Lets a test complete a signal from another thread, the way the
    /// channel does through its waitlist.
    struct Detached<T>(DynamicSignal<T>);
    unsafe impl<T: Send> Send for Detached<T> {}

    /// A timed wait that expired leaves the signal in the starvation state.
    /// When the owner then fails to cancel the signal, because a counterpart
    /// already detached it from the waitlist, it falls back to `wait()`,
    /// which must keep waiting for that counterpart no matter how long it
    /// takes: the counterpart is about to access the owner's stack.
    #[test]
    fn wait_after_expired_timeout_waits_for_committed_counterpart() {
        let mut slot = MaybeUninit::<[usize; 4]>::uninit();
        let sig = pin!(SyncSignal::new(KanalPtr::new_write_address_ptr(
            slot.as_mut_ptr()
        )));
        // the deadline already passed: the wait expires right after
        // announcing that the owner is going to park
        assert!(!sig.wait_timeout(Instant::now()));
        assert!(!sig.is_terminated());
        let counterpart = Detached(sig.dynamic_ptr());
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let counterpart = counterpart;
                // a counterpart that is slower than the spinning phase of
                // wait(), e.g. a preempted thread
                std::thread::sleep(Duration::from_millis(50));
                // SAFETY: the signal is owned by this thread and completed
                // exactly once while its owner is still waiting
                unsafe { counterpart.0.send([7; 4]) }
            });
            assert!(sig.wait(), "wait() gave up on a committed counterpart");
        });
        // SAFETY: wait() reported a successful delivery
        assert_eq!(unsafe { slot.assume_init() }, [7; 4]);
    }

    #[test]
    fn lazy_thread_starvation_send_and_recv_unpark() {
        // Receiver parks into LOCKED_STARVATION; sender completes via write_data
        let mut recv_slot = MaybeUninit::<[usize; 4]>::uninit();
        let recv_sig = pin!(SyncSignal::new(KanalPtr::new_write_address_ptr(
            recv_slot.as_mut_ptr()
        )));
        let detached_recv = Detached(recv_sig.dynamic_ptr());
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let detached_recv = detached_recv;
                std::thread::sleep(Duration::from_millis(20));
                unsafe { detached_recv.0.send([11, 22, 33, 44]) }
            });
            assert!(recv_sig.wait());
        });
        assert_eq!(unsafe { recv_slot.assume_init() }, [11, 22, 33, 44]);

        // Sender parks into LOCKED_STARVATION; receiver completes via read_data_deferred
        let mut send_slot = MaybeUninit::new([55usize, 66, 77, 88]);
        let send_sig =
            pin!(SyncSignal::new(KanalPtr::new_from(send_slot.as_mut_ptr())));
        let detached_send = Detached(send_sig.dynamic_ptr());
        let received = std::thread::scope(|scope| {
            let h = scope.spawn(move || {
                let detached_send = detached_send;
                std::thread::sleep(Duration::from_millis(20));
                unsafe { detached_send.0.recv() }
            });
            assert!(send_sig.wait());
            h.join().unwrap()
        });
        assert_eq!(received, [55, 66, 77, 88]);
    }

    #[test]
    fn lazy_thread_starvation_terminate_unparks() {
        let mut slot = MaybeUninit::<usize>::uninit();
        let sig = pin!(SyncSignal::new(KanalPtr::new_write_address_ptr(
            slot.as_mut_ptr()
        )));
        let counterpart = Detached(sig.dynamic_ptr());
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let counterpart = counterpart;
                std::thread::sleep(Duration::from_millis(20));
                unsafe { counterpart.0.terminate() }
            });
            assert!(!sig.wait());
        });
        assert!(sig.is_terminated());
    }

    #[test]
    fn lazy_thread_timeout_cancel_and_precompleted_wait_timeout() {
        // Expired wait_timeout followed by cancel drops the lazily stored Thread.
        let mut slot = MaybeUninit::<usize>::uninit();
        let sig = pin!(SyncSignal::new(KanalPtr::new_write_address_ptr(
            slot.as_mut_ptr()
        )));
        assert!(!sig.wait_timeout(Instant::now()));
        assert!(!sig.is_terminated());
        unsafe { sig.dynamic_ptr().cancel() };

        // Counterpart completes before wait_timeout parks (fast-path already UNLOCKED).
        let mut slot2 = MaybeUninit::<usize>::uninit();
        let sig2 = pin!(SyncSignal::new(KanalPtr::new_write_address_ptr(
            slot2.as_mut_ptr()
        )));
        unsafe { sig2.dynamic_ptr().send(99) };
        assert!(sig2.wait_timeout(Instant::now() + Duration::from_secs(1)));
        assert_eq!(unsafe { sig2.assume_init() }, 99);
    }

    #[test]
    fn sync_signal_fits_single_cache_guard() {
        assert_eq!(
            core::mem::size_of::<SyncSignal<usize>>(),
            core::mem::size_of::<cacheguard::CacheGuard<usize>>()
        );
    }
}
