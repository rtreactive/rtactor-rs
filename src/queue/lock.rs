//! The lock around the state of a queue.
//!
//! On Linux it is a `pthread` mutex with priority inheritance: a thread that holds it runs at
//! the priority of the highest thread that waits for it. A time-shared thread that is stopped
//! while it holds the lock is thus put back on a processor as soon as a real-time thread needs
//! the lock. The `Mutex` of the standard library has no such protocol: a real-time thread
//! waits for it until the scheduler gets to the thread that holds it, which was measured to
//! take milliseconds on a machine with every processor busy.
//!
//! On the other systems the lock is the `Mutex` of the standard library.

#[cfg(target_os = "linux")]
pub(crate) use inheriting::Lock;
#[cfg(not(target_os = "linux"))]
pub(crate) use plain::Lock;

#[cfg(target_os = "linux")]
mod inheriting {
    use std::cell::UnsafeCell;
    use std::marker::PhantomData;
    use std::mem::MaybeUninit;
    use std::ops::{Deref, DerefMut};
    use std::ptr;

    pub(crate) struct Lock<T> {
        /// In a box: a `pthread` mutex must not move once it is initialised.
        mutex: Box<UnsafeCell<libc::pthread_mutex_t>>,
        value: UnsafeCell<T>,
    }

    // SAFETY: the value is reached through a `Guard` only, which the one thread has that holds
    // the mutex, and a `pthread` mutex may be locked from any thread.
    unsafe impl<T: Send> Sync for Lock<T> {}

    /// Gives the value and releases the lock when it is dropped, on the thread that took it.
    pub(crate) struct Guard<'a, T> {
        lock: &'a Lock<T>,
        /// A `pthread` mutex is released by the thread that locked it.
        not_send: PhantomData<*mut ()>,
    }

    impl<T> Lock<T> {
        pub(crate) fn new(value: T) -> Self {
            let mutex = Box::new(UnsafeCell::new(libc::PTHREAD_MUTEX_INITIALIZER));
            let mut attributes = MaybeUninit::<libc::pthread_mutexattr_t>::uninit();
            // SAFETY: the attributes are initialised by the first call, used while they are,
            // and destroyed once. The mutex is at its final address and nobody else has it.
            unsafe {
                let attributes = attributes.as_mut_ptr();
                assert_eq!(libc::pthread_mutexattr_init(attributes), 0);
                let inherits =
                    libc::pthread_mutexattr_setprotocol(attributes, libc::PTHREAD_PRIO_INHERIT)
                        == 0
                        && libc::pthread_mutex_init(mutex.get(), attributes) == 0;
                libc::pthread_mutexattr_destroy(attributes);
                if !inherits {
                    // A kernel or a sandbox without the protocol: a mutex without it, which
                    // is what the other systems have.
                    assert_eq!(libc::pthread_mutex_init(mutex.get(), ptr::null()), 0);
                }
            }
            Self {
                mutex,
                value: UnsafeCell::new(value),
            }
        }

        pub(crate) fn lock(&self) -> Guard<'_, T> {
            // SAFETY: the mutex was initialised in `new` and lives as long as `self`.
            let result = unsafe { libc::pthread_mutex_lock(self.mutex.get()) };
            // Not a debug assertion: a guard without the lock would be a data race.
            assert_eq!(result, 0, "pthread_mutex_lock");
            Guard {
                lock: self,
                not_send: PhantomData,
            }
        }
    }

    impl<T> Drop for Lock<T> {
        fn drop(&mut self) {
            // SAFETY: initialised in `new`, and not locked: a guard borrows the lock.
            unsafe { libc::pthread_mutex_destroy(self.mutex.get()) };
        }
    }

    impl<T> Deref for Guard<'_, T> {
        type Target = T;

        fn deref(&self) -> &T {
            // SAFETY: this thread holds the mutex for as long as the guard lives.
            unsafe { &*self.lock.value.get() }
        }
    }

    impl<T> DerefMut for Guard<'_, T> {
        fn deref_mut(&mut self) -> &mut T {
            // SAFETY: as above, and the guard is borrowed exclusively.
            unsafe { &mut *self.lock.value.get() }
        }
    }

    impl<T> Drop for Guard<'_, T> {
        fn drop(&mut self) {
            // SAFETY: this thread locked the mutex when it made the guard.
            let result = unsafe { libc::pthread_mutex_unlock(self.lock.mutex.get()) };
            debug_assert_eq!(result, 0, "pthread_mutex_unlock");
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod plain {
    use std::sync::{Mutex, MutexGuard, PoisonError};

    pub(crate) struct Lock<T>(Mutex<T>);

    impl<T> Lock<T> {
        pub(crate) fn new(value: T) -> Self {
            Self(Mutex::new(value))
        }

        pub(crate) fn lock(&self) -> MutexGuard<'_, T> {
            // The queue leaves its state whole at every step: a panic under the lock, which
            // nothing in it calls for, would not break it.
            self.0.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Lock;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::thread;

    #[test]
    fn one_thread_at_a_time_has_the_value() {
        const THREADS: u64 = 4;
        const TURNS: u64 = 10_000;
        let lock = Lock::new(0u64);

        thread::scope(|scope| {
            for _ in 0..THREADS {
                scope.spawn(|| {
                    for _ in 0..TURNS {
                        let mut value = lock.lock();
                        // Read and written apart: two threads in here would lose a count.
                        let read = *value;
                        *value = std::hint::black_box(read) + 1;
                    }
                });
            }
        });

        assert_eq!(*lock.lock(), THREADS * TURNS);
    }

    #[test]
    fn a_panic_under_the_lock_releases_it() {
        let lock = Lock::new(1u8);

        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let _value = lock.lock();
            panic!("under the lock");
        }));

        assert!(panicked.is_err());
        assert_eq!(*lock.lock(), 1);
    }
}
