use branches::likely;
#[cfg(not(loom))]
use lock_api::{GuardSend, RawMutex};

use crate::{
    backoff::*,
    primitives::{AtomicBool, Ordering},
};

pub struct RawMutexLock {
    locked: AtomicBool,
}

#[cfg_attr(loom, allow(dead_code))]
impl RawMutexLock {
    /// Creates an unlocked mutex. The loom build cannot use the lock_api
    /// `INIT` constant as loom atomics are not const-constructible.
    #[cfg(loom)]
    pub(crate) fn new() -> Self {
        RawMutexLock {
            locked: AtomicBool::new(false),
        }
    }
    #[inline(never)]
    fn lock_no_inline(&self) {
        // Test-and-test-and-set: spin on a plain load and only attempt the
        // CAS when the lock is observed free, so waiters do not bounce the
        // cache line between cores while the lock is held.
        spin_cond(|| !self.locked.load(Ordering::Relaxed) && self.try_lock());
    }
    #[inline(always)]
    pub(crate) fn lock(&self) {
        if likely(self.try_lock()) {
            return;
        }
        self.lock_no_inline();
    }
    #[inline(always)]
    pub(crate) fn try_lock(&self) -> bool {
        likely(
            self.locked
                .compare_exchange(
                    false,
                    true,
                    Ordering::Acquire,
                    Ordering::Relaxed,
                )
                .is_ok(),
        )
    }
    #[inline(always)]
    pub(crate) unsafe fn unlock(&self) {
        self.locked.store(false, Ordering::Release);
    }
}

#[cfg(not(loom))]
unsafe impl RawMutex for RawMutexLock {
    #[allow(clippy::declare_interior_mutable_const)]
    const INIT: RawMutexLock = RawMutexLock {
        locked: AtomicBool::new(false),
    };
    // The lock keeps no state for an acquisition, and its guard can be
    // sent to another thread and unlocked there.
    type Guard = GuardSend;
    #[inline(always)]
    fn lock(&self) -> GuardSend {
        RawMutexLock::lock(self);
        GuardSend::new()
    }

    #[inline(always)]
    fn try_lock(&self) -> Option<GuardSend> {
        if RawMutexLock::try_lock(self) {
            Some(GuardSend::new())
        } else {
            None
        }
    }

    #[inline(always)]
    unsafe fn unlock(&self, _guard: GuardSend) {
        RawMutexLock::unlock(self)
    }

    #[inline(always)]
    fn is_locked(&self) -> bool {
        self.locked.load(Ordering::Relaxed)
    }
}
#[cfg(not(loom))]
#[allow(dead_code)]
pub type Mutex<T> = lock_api::Mutex<RawMutexLock, T>;
#[cfg(all(not(feature = "std-mutex"), not(loom)))]
pub type MutexGuard<'a, T> = lock_api::MutexGuard<'a, RawMutexLock, T>;

#[cfg(all(loom, test))]
mod tests {
    use loom::{cell::UnsafeCell, sync::Arc, thread};

    use super::RawMutexLock;

    /// Two threads incrementing a shared counter under the raw lock: loom
    /// verifies mutual exclusion and that unlock(Release)/lock(Acquire)
    /// publishes the protected data, flagging any racy interleaving through
    /// the UnsafeCell access tracking.
    #[test]
    fn loom_raw_mutex_provides_mutual_exclusion() {
        loom::model(|| {
            let shared =
                Arc::new((RawMutexLock::new(), UnsafeCell::new(0usize)));
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let shared = shared.clone();
                    thread::spawn(move || {
                        shared.0.lock();
                        shared.1.with_mut(|p| unsafe { *p += 1 });
                        unsafe { shared.0.unlock() };
                    })
                })
                .collect();
            for handle in handles {
                handle.join().unwrap();
            }
            shared.0.lock();
            let value = shared.1.with(|p| unsafe { *p });
            unsafe { shared.0.unlock() };
            assert_eq!(value, 2);
        });
    }

    /// try_lock must fail while the lock is held and the successful path
    /// must still synchronize with the previous critical section.
    #[test]
    fn loom_raw_mutex_try_lock() {
        loom::model(|| {
            let shared =
                Arc::new((RawMutexLock::new(), UnsafeCell::new(0usize)));
            let worker = {
                let shared = shared.clone();
                thread::spawn(move || {
                    shared.0.lock();
                    shared.1.with_mut(|p| unsafe { *p += 1 });
                    unsafe { shared.0.unlock() };
                })
            };
            if shared.0.try_lock() {
                shared.1.with_mut(|p| unsafe { *p += 1 });
                unsafe { shared.0.unlock() };
            }
            worker.join().unwrap();
            shared.0.lock();
            let value = shared.1.with(|p| unsafe { *p });
            unsafe { shared.0.unlock() };
            assert!(value == 1 || value == 2);
        });
    }
}
