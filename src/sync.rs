//! Locks for long-held, thread-shared state (network stack, NICs, disk, file system).
//!
//! `Mutex` is a spin lock that yields to other threads while it waits instead of burning the
//! rest of its time slice: the holder may be a preempted thread that needs the CPU to finish.
//! Take it only with interrupts enabled and never in an IRQ handler. Data shared with IRQ
//! handlers keeps using `spin::Mutex` locked with interrupts disabled.

pub use spin::MutexGuard;

pub struct Mutex<T>(spin::Mutex<T>);

impl<T> Mutex<T> {
    pub const fn new(value: T) -> Self {
        Self(spin::Mutex::new(value))
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        loop {
            if let Some(guard) = self.0.try_lock() {
                return guard;
            }
            crate::sched::yield_now();
        }
    }

    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        self.0.try_lock()
    }
}

/// A "one at a time" flag for commands that can't run twice at once (each shell session is
/// its own thread): `try_claim` fails while another holder has it; dropping the guard frees it.
pub struct Exclusive(core::sync::atomic::AtomicBool);

pub struct ExclusiveGuard<'a>(&'a Exclusive);

impl Exclusive {
    pub const fn new() -> Self {
        Self(core::sync::atomic::AtomicBool::new(false))
    }

    pub fn try_claim(&self) -> Option<ExclusiveGuard<'_>> {
        use core::sync::atomic::Ordering;
        (!self.0.swap(true, Ordering::Acquire)).then_some(ExclusiveGuard(self))
    }
}

impl Drop for ExclusiveGuard<'_> {
    fn drop(&mut self) {
        self.0.0.store(false, core::sync::atomic::Ordering::Release);
    }
}
