//! Synchronisation primitives for kernel code.

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

/// A spinlock that masks interrupts while held, so interrupt handlers can
/// take the same locks without deadlocking against the code they interrupted.
pub struct SpinLock<T> {
    locked: AtomicBool,
    data: UnsafeCell<T>,
}

// SAFETY: access to `data` is serialised by `locked`.
unsafe impl<T: Send> Sync for SpinLock<T> {}
unsafe impl<T: Send> Send for SpinLock<T> {}

pub struct SpinGuard<'a, T> {
    lock: &'a SpinLock<T>,
    irq_was_on: bool,
}

impl<T> SpinLock<T> {
    pub const fn new(value: T) -> Self {
        SpinLock { locked: AtomicBool::new(false), data: UnsafeCell::new(value) }
    }

    pub fn lock(&self) -> SpinGuard<'_, T> {
        let irq_was_on = x86::interrupts_enabled();
        unsafe { x86::cli() };
        while self.locked.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            while self.locked.load(Ordering::Relaxed) {
                x86::pause();
            }
        }
        SpinGuard { lock: self, irq_was_on }
    }

    pub fn try_lock(&self) -> Option<SpinGuard<'_, T>> {
        let irq_was_on = x86::interrupts_enabled();
        unsafe { x86::cli() };
        if self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            Some(SpinGuard { lock: self, irq_was_on })
        } else {
            if irq_was_on {
                unsafe { x86::sti() };
            }
            None
        }
    }

    /// Breaks the lock. Only for the panic path, when the holder will never
    /// run again.
    ///
    /// # Safety
    /// No other CPU may be inside the critical section.
    pub unsafe fn force_unlock(&self) {
        self.locked.store(false, Ordering::Release);
    }
}

impl<T> Deref for SpinGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for SpinGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for SpinGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
        if self.irq_was_on {
            unsafe { x86::sti() };
        }
    }
}

/// A cell for statics that are written during single-threaded early boot and
/// then only read (descriptor tables and the like).
pub struct BootCell<T>(UnsafeCell<T>);

// SAFETY: callers uphold the write-once-during-boot discipline.
unsafe impl<T> Sync for BootCell<T> {}

impl<T> BootCell<T> {
    pub const fn new(value: T) -> Self {
        BootCell(UnsafeCell::new(value))
    }
    pub fn get(&self) -> *mut T {
        self.0.get()
    }
}
