//! The queue of a dispatcher and of a mailbox: bounded, many senders, one receiver.
//!
//! It is not the channel of the standard library, which a receiver at a real-time priority
//! cannot use safely. In `std::sync::mpsc::sync_channel` a sender reserves a slot and then
//! writes it, and a receiver that finds the slot reserved and not yet written tries again
//! without sleeping. A real-time receiver that comes onto the processor of a time-shared
//! sender between the two steps spins there, the sender cannot finish, and the receiver is
//! stopped until the scheduler moves the sender to another processor: 0.1 s and more were
//! measured on a machine with every processor busy.
//!
//! Here nobody waits for a thread that does not run:
//! - The messages are in a ring buffer behind a lock with priority inheritance (see
//!   [`lock`]): a thread stopped under the lock runs at the priority of the one that waits
//!   for it.
//! - A receiver that finds the queue empty raises a flag under the lock and parks.
//! - A sender that finds the flag up unparks the receiver before it releases the lock, not
//!   after. `Thread::unpark` makes its system call only for the caller that finds the thread
//!   parked, and a later caller returns at once: a time-shared sender stopped inside `unpark`
//!   holds the wake of every later sender. Under the lock, the next sender waits for the lock
//!   and lends the stopped one its priority.
//! - No message is dropped under the lock: the drop of a message is code of the user, which
//!   may send to this queue.
//!
//! A send never waits for room and nothing is allocated once the queue is made.
//!
//! Where the system has no priority inheritance (see [`lock`]) the queue does not spin
//! either, but a real-time thread can wait for the lock as long as the scheduler leaves a
//! time-shared thread that holds it.

mod lock;

use lock::Lock;
use std::cell::Cell;
use std::collections::VecDeque;
use std::fmt;
use std::marker::PhantomData;
use std::mem;
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::sync::Arc;
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

/// Makes a queue that holds `size` messages.
///
/// A queue of size 0 is a rendezvous: it takes one message while the receiver waits for it,
/// and is full otherwise.
pub(crate) fn channel<T>(size: usize) -> (Sender<T>, Receiver<T>) {
    let shared = Arc::new(Shared {
        size,
        state: Lock::new(State {
            // Room for the one message of a rendezvous as well.
            messages: VecDeque::with_capacity(size.max(1)),
            waiting: false,
            receiver: None,
            closed: false,
        }),
    });
    let sender = Sender {
        shared: Arc::clone(&shared),
    };
    let receiver = Receiver {
        shared,
        not_sync: PhantomData,
    };
    (sender, receiver)
}

/// The sending side, one pointer wide: every address holds a clone of it.
pub(crate) struct Sender<T> {
    shared: Arc<Shared<T>>,
}

/// The receiving side. It never finds the queue without a sender: the dispatcher or the
/// mailbox that owns it keeps one for its addresses.
pub(crate) struct Receiver<T> {
    shared: Arc<Shared<T>>,
    /// One thread at a time receives: the queue wakes one.
    not_sync: PhantomData<Cell<()>>,
}

/// Why a message was not taken, with the message.
pub(crate) enum TrySendError<T> {
    Full(T),
    /// The receiver is gone.
    Disconnected(T),
}

struct Shared<T> {
    size: usize,
    state: Lock<State<T>>,
}

struct State<T> {
    messages: VecDeque<T>,
    /// The receiver found the queue empty and parks until a sender unparks it.
    waiting: bool,
    /// The thread that waited last.
    receiver: Option<Thread>,
    /// The receiver is gone: nothing is taken any more.
    closed: bool,
}

impl<T> State<T> {
    fn has_room(&self, size: usize) -> bool {
        self.messages.len() < size || (size == 0 && self.waiting && self.messages.is_empty())
    }
}

impl<T> Sender<T> {
    /// Puts a message in the queue, or gives it back at once.
    pub(crate) fn try_send(&self, message: T) -> Result<(), TrySendError<T>> {
        let mut state = self.shared.state.lock();
        if state.closed {
            return Err(TrySendError::Disconnected(message));
        }
        if !state.has_room(self.shared.size) {
            return Err(TrySendError::Full(message));
        }
        state.messages.push_back(message);
        if state.waiting {
            if let Some(receiver) = &state.receiver {
                // Under the lock, see the documentation of the module. The flag stays up
                // until the receiver runs: every sender before that unparks, which costs
                // little once the first has done it.
                receiver.unpark();
            }
        }
        Ok(())
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T> fmt::Debug for Sender<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Sender").finish_non_exhaustive()
    }
}

// As the channel of the standard library: a panic leaves the state of the queue whole, and
// an address stays usable across `catch_unwind`.
impl<T> UnwindSafe for Sender<T> {}
impl<T> RefUnwindSafe for Sender<T> {}
impl<T> UnwindSafe for Receiver<T> {}
impl<T> RefUnwindSafe for Receiver<T> {}

impl<T> Receiver<T> {
    /// Takes the oldest message, if there is one.
    pub(crate) fn try_recv(&self) -> Option<T> {
        self.shared.state.lock().messages.pop_front()
    }

    /// Takes the oldest message, and waits up to `timeout` for one when the queue is empty.
    pub(crate) fn recv_timeout(&self, timeout: Duration) -> Option<T> {
        if timeout.is_zero() {
            return self.try_recv();
        }
        // No deadline for a timeout beyond what an `Instant` holds, as `Duration::MAX` is.
        let deadline = Instant::now().checked_add(timeout);
        let current = thread::current();
        loop {
            let (message, previous) = {
                let mut state = self.shared.state.lock();
                let message = state.messages.pop_front();
                state.waiting = message.is_none();
                let moved =
                    state.waiting && state.receiver.as_ref().map(Thread::id) != Some(current.id());
                let previous = if moved {
                    state.receiver.replace(current.clone())
                } else {
                    None
                };
                (message, previous)
            };
            // The handle of a thread that ended frees memory: not under the lock.
            drop(previous);
            if message.is_some() {
                return message;
            }

            // A sender that puts a message from here on finds the flag and unparks. Parking
            // returns for other reasons too: the loop looks at the queue again.
            let Some(deadline) = deadline else {
                thread::park();
                continue;
            };
            match deadline.checked_duration_since(Instant::now()) {
                Some(left) if !left.is_zero() => thread::park_timeout(left),
                _ => {
                    let mut state = self.shared.state.lock();
                    state.waiting = false;
                    return state.messages.pop_front();
                }
            }
        }
    }
}

impl<T> Drop for Receiver<T> {
    /// Closes the queue and drops the messages left in it. They are not left to the last
    /// sender: a message can hold an address of its own queue, which would then never go.
    fn drop(&mut self) {
        let (messages, receiver) = {
            let mut state = self.shared.state.lock();
            state.closed = true;
            state.waiting = false;
            (mem::take(&mut state.messages), state.receiver.take())
        };
        drop(receiver);
        drop(messages);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sender_is_one_pointer_wide() {
        assert_eq!(mem::size_of::<Sender<[u8; 64]>>(), mem::size_of::<usize>());
    }

    #[test]
    fn a_queue_does_not_grow() {
        let (sender, receiver) = channel::<u32>(3);
        let capacity = receiver.shared.state.lock().messages.capacity();

        for turn in 0..10 {
            while sender.try_send(turn).is_ok() {}
            assert_eq!(receiver.shared.state.lock().messages.len(), 3);
            while receiver.try_recv().is_some() {}
        }

        assert_eq!(receiver.shared.state.lock().messages.capacity(), capacity);
    }

    #[test]
    fn a_rendezvous_takes_one_message_for_a_receiver_that_waits() {
        let (sender, receiver) = channel::<u32>(0);
        assert!(matches!(sender.try_send(1), Err(TrySendError::Full(1))));

        // As a receiver that waits, without the wait.
        receiver.shared.state.lock().waiting = true;
        assert!(sender.try_send(2).is_ok());
        assert!(matches!(sender.try_send(3), Err(TrySendError::Full(3))));

        // The receiver takes the message and the flag down.
        assert_eq!(receiver.recv_timeout(Duration::from_nanos(1)), Some(2));
        assert!(!receiver.shared.state.lock().waiting);
        assert!(matches!(sender.try_send(4), Err(TrySendError::Full(4))));
    }

    #[test]
    fn a_receive_that_ends_takes_the_flag_down() {
        let (sender, receiver) = channel::<u32>(1);

        assert_eq!(receiver.recv_timeout(Duration::from_millis(1)), None);
        assert!(!receiver.shared.state.lock().waiting);

        assert!(sender.try_send(1).is_ok());
        assert_eq!(receiver.recv_timeout(Duration::MAX), Some(1));
        assert!(!receiver.shared.state.lock().waiting);
    }

    #[test]
    fn a_closed_queue_gives_the_message_back() {
        let (sender, receiver) = channel::<u32>(1);
        drop(receiver);

        assert!(matches!(
            sender.try_send(1),
            Err(TrySendError::Disconnected(1))
        ));
    }
}
