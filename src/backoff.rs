/// This module provides various backoff strategies that can be used to
/// reduce the amount of busy waiting and improve the efficiency of
/// concurrent systems.
///
/// The main idea behind separating backoff into an independent module is
/// that it makes it easier to test and compare different backoff
/// solutions.
///
/// Under loom (`--cfg loom`) every strategy collapses into a plain yield
/// loop: loom neither models time nor benefits from spinning, and the
/// global statics used for randomization/parallelism detection must not
/// take part in the modeled executions.
#[cfg(not(loom))]
use core::{
    cell::Cell,
    num::NonZeroUsize,
    sync::atomic::{AtomicU32, AtomicUsize, Ordering},
    time::Duration,
};
#[cfg(not(loom))]
use std::thread;

#[cfg(not(loom))]
use branches::{likely, unlikely};

#[cfg(not(loom))]
/// Puts the current thread to sleep for a specified duration.
#[inline(always)]
pub fn sleep(dur: Duration) {
    thread::sleep(dur)
}

/// Emits a CPU instruction that signals the processor that it is in a spin
/// loop.
#[cfg(not(loom))]
#[allow(dead_code)]
#[inline(always)]
pub fn spin_hint() {
    std::hint::spin_loop()
}

/// Yields the thread to the scheduler.
#[cfg(not(loom))]
#[allow(dead_code)]
#[inline(always)]
pub fn yield_os() {
    // On Unix systems, this function uses libc's sched_yield(), which
    // cooperatively gives up a random timeslice to another thread. On
    // Windows systems, it uses SwitchToThread(), which does the same thing.
    std::thread::yield_now();
}

/// Spins in a loop for a finite amount of time.
#[cfg(not(loom))]
#[allow(dead_code)]
#[inline(always)]
pub fn spin_wait(count: usize) {
    for _ in 0..count {
        spin_hint();
    }
}

/// Yields the thread to the scheduler for a short random duration.
/// This function is implemented using a simple 7-bit pseudo random number
/// generator based on an atomic fetch-and-add operation.
#[cfg(not(loom))]
#[allow(dead_code)]
#[inline(always)]
pub fn spin_rand() {
    // This number will be added to the calculated pseudo-random number to avoid
    // short spins.
    const OFFSET: usize = 1 << 6;
    spin_wait((random_u7() as usize).wrapping_add(OFFSET));
}

/// Initializes a non-zero per-thread seed once from a process-wide counter.
#[cfg(not(loom))]
#[cold]
fn init_thread_seed() -> u32 {
    static NEXT_SEED: AtomicU32 = AtomicU32::new(1);
    let mut s = NEXT_SEED.fetch_add(1, Ordering::Relaxed);
    // SplitMix32 finalizer so concurrent threads start with dispersed states.
    s = s.wrapping_add(0x9E37_79B9);
    s = (s ^ (s >> 16)).wrapping_mul(0x85EB_CA6B);
    s = (s ^ (s >> 13)).wrapping_mul(0xC2B2_AE35);
    s ^= s >> 16;
    if s == 0 {
        0x6D2B_79F5
    } else {
        s
    }
}

/// Generates a 7-bit pseudo-random number using a thread-local xorshift32
/// generator. Keeping the RNG state per thread avoids bouncing a shared cache
/// line across cores during contended backoff spinning.
#[cfg(not(loom))]
#[allow(dead_code)]
#[inline(always)]
fn random_u7() -> u8 {
    thread_local! {
        static STATE: Cell<u32> = const { Cell::new(0) };
    }
    STATE.with(|cell| {
        let mut x = cell.get();
        if unlikely(x == 0) {
            x = init_thread_seed();
        }
        // xorshift32 (period 2^32 - 1); never reaches 0 from a non-zero state.
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        cell.set(x);
        (x >> 25) as u8
    })
}

/// Retrieves the available degree of parallelism.
/// If the degree of parallelism has not been computed yet, it computes and
/// stores it in the PARALLELISM atomic variable. The degree of parallelism
/// typically corresponds to the number of processor cores that can execute
/// threads concurrently.
#[cfg(not(loom))]
#[inline(always)]
pub fn get_parallelism() -> usize {
    static PARALLELISM: AtomicUsize = AtomicUsize::new(0);
    let mut p = PARALLELISM.load(Ordering::Relaxed);
    // If the parallelism degree has not been computed yet.
    if unlikely(p == 0) {
        // Try to get the degree of parallelism from available_parallelism.
        // If it is not available, default to 1.
        p = usize::from(
            thread::available_parallelism()
                .unwrap_or(NonZeroUsize::new(1).unwrap()),
        );
        PARALLELISM.store(p, Ordering::Release);
    }
    // Return the computed degree of parallelism.
    p
}

/// Spins until the specified condition becomes true.
/// This function uses a combination of spinning, yielding, and sleeping to
/// reduce busy waiting and improve the efficiency of concurrent systems.
///
/// The function starts with a short spinning phase, followed by a longer
/// spinning and yielding phase, and finally a phase with zero-length
/// sleeping and yielding.
///
/// The function uses a geometric backoff strategy to increase the spin time
/// between each phase. The spin time starts at 8 iterations and doubles after
/// each unsuccessful iteration, up to a maximum of 2^30 iterations.
///
/// The function also uses a simple randomization strategy to introduce some
/// variation into the spin time.
///
/// The function takes a closure that returns a boolean value indicating whether
/// the condition has been met. The function returns when the condition is true.
#[cfg(not(loom))]
#[allow(dead_code)]
#[inline(always)]
pub fn spin_cond<F: Fn() -> bool>(cond: F) {
    if get_parallelism() == 1 {
        // For environments with limited resources, such as small Virtual
        // Private Servers (VPS) or single-core systems, active spinning
        // may lead to inefficient CPU usage without performance
        // benefits. This is due to the fact that there's
        // only one thread of execution, making it impossible for another thread
        // to make progress during the spin wait period.
        while unlikely(!cond()) {
            yield_os();
        }
        return;
    }

    const NO_YIELD: usize = 1;
    const SPIN_YIELD: usize = 1;
    const ZERO_SLEEP: usize = 2;
    const SPINS: u32 = 8;
    let mut spins: u32 = SPINS;

    // Short spinning phase
    for _ in 0..NO_YIELD {
        for _ in 0..SPINS / 2 {
            if likely(cond()) {
                return;
            }
            spin_hint();
        }
    }

    // Longer spinning and yielding phase
    let mut sleep_ns: u64 = 1 << 16;
    loop {
        for _ in 0..SPIN_YIELD {
            spin_rand();

            for _ in 0..spins {
                if likely(cond()) {
                    return;
                }
            }
        }

        // Phase with zero-length sleeping and yielding
        for _ in 0..ZERO_SLEEP {
            sleep(Duration::from_nanos(0));

            for _ in 0..spins {
                if likely(cond()) {
                    return;
                }
            }
        }

        // Geometric backoff
        if spins < (1 << 30) {
            spins <<= 1;
        }
        // Gradual sleep backoff up to ~1ms
        sleep(Duration::from_nanos(sleep_ns));
        if sleep_ns < (1 << 20) {
            sleep_ns <<= 1;
        }
    }
}

/// Loom variant of `spin_cond`: a plain yield loop. Each yield is a loom
/// scheduling point, letting the model explore the interleavings without
/// the timed/randomized phases of the real backoff.
#[cfg(loom)]
pub fn spin_cond<F: Fn() -> bool>(cond: F) {
    while !cond() {
        crate::primitives::yield_now();
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use core::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::{random_u7, spin_cond};

    #[test]
    fn random_u7_range_and_per_thread_dispersion() {
        let sequences: Vec<Vec<u8>> = (0..4)
            .map(|_| {
                std::thread::spawn(|| {
                    (0..64)
                        .map(|_| {
                            let v = random_u7();
                            assert!(v < 128);
                            v
                        })
                        .collect()
                })
                .join()
                .unwrap()
            })
            .collect();
        for seq in &sequences {
            assert!(seq.iter().any(|&v| v != seq[0]));
        }
        assert_ne!(sequences[0], sequences[1]);
        assert_ne!(sequences[1], sequences[2]);
    }

    #[test]
    fn spin_cond_exits_after_delayed_signal() {
        let ready = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(2));
                ready.store(true, Ordering::Release);
            });
            spin_cond(|| ready.load(Ordering::Acquire));
        });
        assert!(ready.load(Ordering::Acquire));
    }
}
