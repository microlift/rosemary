//! Locks for this layer's own state, which put off signals while they are held.
//!
//! A signal's handler may call anything here that POSIX says it may, and on Linux none
//! of that waits for what it interrupted. So a thread is not interrupted while it holds
//! one of these; it looks for signals itself when it lets go.

use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::sync::{self, MutexGuard, RwLockReadGuard, RwLockWriteGuard};

use super::thread::Thread;

/// Keeps the calling thread from being interrupted until this is dropped.
pub(crate) struct Deferred(Option<&'static Thread>, PhantomData<*const ()>);

impl Deferred {
    pub fn new() -> Self {
        // A thread with no record is one no signal is sent to.
        let thread = super::thread::existing();
        if let Some(thread) = thread {
            thread.signals.defer();
        }
        Deferred(thread, PhantomData)
    }
}

impl Drop for Deferred {
    fn drop(&mut self) {
        if let Some(thread) = self.0
            && thread.signals.resume()
        {
            super::signal::deliver_pending();
        }
    }
}

/// A guard, and what it keeps away. Dropped in this order.
pub(crate) struct Held<G>(G, #[allow(dead_code)] Deferred);

impl<G: Deref> Deref for Held<G> {
    type Target = G::Target;

    fn deref(&self) -> &G::Target {
        &self.0
    }
}

impl<G: DerefMut> DerefMut for Held<G> {
    fn deref_mut(&mut self) -> &mut G::Target {
        &mut self.0
    }
}

#[derive(Default)]
pub(crate) struct Mutex<T>(sync::Mutex<T>);

impl<T> Mutex<T> {
    pub const fn new(value: T) -> Self {
        Mutex(sync::Mutex::new(value))
    }

    pub fn lock(&self) -> Held<MutexGuard<'_, T>> {
        let deferred = Deferred::new();
        Held(self.0.lock().unwrap_or_else(|e| e.into_inner()), deferred)
    }

    pub fn try_lock(&self) -> Option<Held<MutexGuard<'_, T>>> {
        let deferred = Deferred::new();
        match self.0.try_lock() {
            Ok(guard) => Some(Held(guard, deferred)),
            Err(sync::TryLockError::Poisoned(e)) => Some(Held(e.into_inner(), deferred)),
            Err(sync::TryLockError::WouldBlock) => None,
        }
    }
}

pub(crate) struct RwLock<T>(sync::RwLock<T>);

impl<T> RwLock<T> {
    pub const fn new(value: T) -> Self {
        RwLock(sync::RwLock::new(value))
    }

    pub fn read(&self) -> Held<RwLockReadGuard<'_, T>> {
        let deferred = Deferred::new();
        Held(self.0.read().unwrap_or_else(|e| e.into_inner()), deferred)
    }

    pub fn write(&self) -> Held<RwLockWriteGuard<'_, T>> {
        let deferred = Deferred::new();
        Held(self.0.write().unwrap_or_else(|e| e.into_inner()), deferred)
    }
}
