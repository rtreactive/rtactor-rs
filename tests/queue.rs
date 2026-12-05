//! What the queue of a mailbox and of a dispatcher promises, checked through the public
//! interface: the tests hold for any queue behind it.

use assert2::{assert, let_assert};
use rstest::rstest;
use rtactor::dispatcher::{self, Dispatcher};
use rtactor::{
    mpsc_dispatcher, send_notification, spawn_dispatcher, ActiveMailbox, Addr, Behavior,
    DummyBehavior, Error, Message, MpscDispatcher, ProcessContext,
};
use std::mem::size_of;
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);

const SENDERS: usize = 4;
const MESSAGES_OF_A_SENDER: u32 = 2_000;

/// A dispatcher that nobody runs: its queue only fills.
fn idle_dispatcher(queue_size: usize) -> (MpscDispatcher, Addr) {
    let mut dispatcher = mpsc_dispatcher::Builder::new(queue_size).build();
    let addr = dispatcher.register_reactive(Box::<DummyBehavior>::default());
    (dispatcher, addr)
}

/// Sends `(sender, sequence)` for every sequence number, and again when the queue is full.
fn send_sequence(dst: &Addr, sender: usize) {
    let deadline = Instant::now() + TIMEOUT;
    for sequence in 0..MESSAGES_OF_A_SENDER {
        loop {
            match send_notification(dst, (sender, sequence)) {
                Ok(()) => break,
                Err(Error::QueueFull) if Instant::now() < deadline => thread::yield_now(),
                Err(error) => panic!("sender {sender}, message {sequence}: {error:?}"),
            }
        }
    }
}

/// Counts the messages of each sender and those that did not come in the order sent.
#[derive(Default)]
struct OrderChecker {
    next: [u32; SENDERS],
    out_of_order: u32,
}

impl OrderChecker {
    fn add(&mut self, message: &Message) {
        let_assert!(Message::Notification(notification) = message);
        let_assert!(Some(&(sender, sequence)) = notification.data.downcast_ref::<(usize, u32)>());
        self.out_of_order += u32::from(sequence != self.next[sender]);
        self.next[sender] = sequence + 1;
    }
}

impl Behavior for OrderChecker {
    fn process_message(&mut self, context: &mut ProcessContext, msg: &Message) {
        match msg {
            Message::Request(request) => {
                context.send_response(request, (self.next, self.out_of_order))
            }
            message => self.add(message),
        }
    }
}

#[rstest]
fn a_mailbox_is_full_at_its_queue_size(#[values(1, 3, 100)] queue_size: usize) {
    let mut mailbox = ActiveMailbox::new(queue_size);
    let addr = mailbox.addr();

    for _ in 0..queue_size {
        let_assert!(Ok(()) = send_notification(&addr, ()));
    }
    let_assert!(Err(Error::QueueFull) = send_notification(&addr, ()));

    let_assert!(Ok(_) = mailbox.try_get_message());
    let_assert!(Ok(()) = send_notification(&addr, ()));
    let_assert!(Err(Error::QueueFull) = send_notification(&addr, ()));
}

#[rstest]
fn a_dispatcher_is_full_at_its_queue_size(#[values(1, 3, 100)] queue_size: usize) {
    let (_dispatcher, addr) = idle_dispatcher(queue_size);

    for _ in 0..queue_size {
        let_assert!(Ok(()) = send_notification(&addr, ()));
    }
    let_assert!(Err(Error::QueueFull) = send_notification(&addr, ()));

    let mut requester = ActiveMailbox::new(1);
    let_assert!(Err(Error::QueueFull) = requester.request_for::<_, ()>(&addr, (), TIMEOUT));
}

#[test]
fn an_address_is_unreachable_once_its_mailbox_is_gone() {
    let mailbox = ActiveMailbox::new(1);
    let addr = mailbox.addr();
    // Full as well: that the mailbox is gone is what the sender has to learn.
    let_assert!(Ok(()) = send_notification(&addr, ()));
    drop(mailbox);

    let_assert!(Err(Error::AddrUnreachable) = send_notification(&addr, ()));
    let mut requester = ActiveMailbox::new(1);
    let_assert!(Err(Error::AddrUnreachable) = requester.request_for::<_, ()>(&addr, (), TIMEOUT));
}

#[test]
fn an_address_is_unreachable_once_its_dispatcher_is_dropped() {
    let (dispatcher, addr) = idle_dispatcher(1);
    let_assert!(Ok(()) = send_notification(&addr, ()));
    drop(dispatcher);

    let_assert!(Err(Error::AddrUnreachable) = send_notification(&addr, ()));
    let mut requester = ActiveMailbox::new(1);
    let_assert!(Err(Error::AddrUnreachable) = requester.request_for::<_, ()>(&addr, (), TIMEOUT));
}

#[test]
fn an_address_is_unreachable_once_its_dispatcher_has_stopped() {
    let (dispatcher_addr, dispatcher_thread, addr) = spawn_dispatcher(10, |dispatcher| {
        dispatcher.register_reactive(Box::<DummyBehavior>::default())
    });
    let_assert!(Ok(()) = send_notification(&addr, ()));

    let_assert!(Ok(()) = dispatcher::SyncAccessor::new(&dispatcher_addr).stop_dispatcher(TIMEOUT));
    let_assert!(Ok(()) = dispatcher_thread.join());

    let_assert!(Err(Error::AddrUnreachable) = send_notification(&addr, ()));
    let_assert!(Err(Error::AddrUnreachable) = send_notification(&dispatcher_addr, ()));
}

#[test]
fn a_mailbox_gets_the_messages_of_each_sender_in_the_order_sent() {
    // A small queue: the senders find it full and the receiver finds it empty all the time.
    let mut mailbox = ActiveMailbox::new(4);
    let addr = mailbox.addr();
    let mut checker = OrderChecker::default();

    thread::scope(|scope| {
        for sender in 0..SENDERS {
            let addr = addr.clone();
            scope.spawn(move || send_sequence(&addr, sender));
        }
        for _ in 0..SENDERS * MESSAGES_OF_A_SENDER as usize {
            let_assert!(Ok(message) = mailbox.wait_message_for(TIMEOUT));
            checker.add(&message);
        }
    });

    assert!(checker.out_of_order == 0);
    assert!(checker.next == [MESSAGES_OF_A_SENDER; SENDERS]);
    let_assert!(Err(Error::NoMessage) = mailbox.try_get_message());
}

#[test]
fn a_dispatcher_gets_the_messages_of_each_sender_in_the_order_sent() {
    let (dispatcher_addr, dispatcher_thread, addr) = spawn_dispatcher(4, |dispatcher| {
        dispatcher.register_reactive(Box::<OrderChecker>::default())
    });

    thread::scope(|scope| {
        for sender in 0..SENDERS {
            let addr = addr.clone();
            scope.spawn(move || send_sequence(&addr, sender));
        }
    });

    let mut requester = ActiveMailbox::new(1);
    let deadline = Instant::now() + TIMEOUT;
    let counted = loop {
        match requester.request_for::<_, ([u32; SENDERS], u32)>(&addr, (), TIMEOUT) {
            // The last messages of the senders are still in the queue.
            Err(Error::QueueFull) if Instant::now() < deadline => thread::yield_now(),
            result => break result,
        }
    };
    let_assert!(Ok((next, out_of_order)) = counted);
    assert!(out_of_order == 0);
    assert!(next == [MESSAGES_OF_A_SENDER; SENDERS]);

    let_assert!(Ok(()) = dispatcher::SyncAccessor::new(&dispatcher_addr).stop_dispatcher(TIMEOUT));
    let_assert!(Ok(()) = dispatcher_thread.join());
}

#[test]
fn a_mailbox_without_a_message_times_out() {
    let mut mailbox = ActiveMailbox::new(1);

    let_assert!(Err(Error::NoMessage) = mailbox.try_get_message());
    let_assert!(Err(Error::Timeout) = mailbox.wait_message_for(Duration::ZERO));

    let timeout = Duration::from_millis(50);
    let before = Instant::now();
    let_assert!(Err(Error::Timeout) = mailbox.wait_message_for(timeout));
    assert!(before.elapsed() >= timeout);
}

#[rstest]
fn a_mailbox_that_waits_gets_a_message_sent_later(
    #[values(TIMEOUT, Duration::MAX)] timeout: Duration,
) {
    let mut mailbox = ActiveMailbox::new(1);
    let addr = mailbox.addr();
    let sender = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        send_notification(&addr, 7u8)
    });

    let before = Instant::now();
    let_assert!(Ok(Message::Notification(notification)) = mailbox.wait_message_for(timeout));
    assert!(before.elapsed() < TIMEOUT);
    assert!(notification.data.downcast_ref::<u8>() == Some(&7));
    let_assert!(Ok(Ok(())) = sender.join());
}

/// A receiver is woken where it waits, not where it waited before.
#[test]
fn a_mailbox_that_moved_to_another_thread_gets_a_message_there() {
    let mut mailbox = ActiveMailbox::new(1);
    let addr = mailbox.addr();
    let_assert!(Err(Error::Timeout) = mailbox.wait_message_for(Duration::from_millis(1)));

    let receiver = thread::spawn(move || mailbox.wait_message_for(TIMEOUT));
    thread::sleep(Duration::from_millis(50));
    let_assert!(Ok(()) = send_notification(&addr, 7u8));

    let_assert!(Ok(Ok(Message::Notification(notification))) = receiver.join());
    assert!(notification.data.downcast_ref::<u8>() == Some(&7));
}

#[test]
fn the_messages_left_are_dropped_with_the_mailbox() {
    let witness = Arc::new(());
    let mailbox = ActiveMailbox::new(2);
    let addr = mailbox.addr();
    let_assert!(Ok(()) = send_notification(&addr, Arc::clone(&witness)));
    // A message that holds an address of the mailbox it waits in: a queue that lived as long
    // as its addresses would keep it for ever.
    let_assert!(Ok(()) = send_notification(&addr, (addr.clone(), Arc::clone(&witness))));

    drop(mailbox);

    assert!(Arc::strong_count(&witness) == 1);
    assert!(addr.is_valid());
}

#[test]
fn the_messages_left_are_dropped_with_the_dispatcher() {
    let witness = Arc::new(());
    let (dispatcher, addr) = idle_dispatcher(2);
    let_assert!(Ok(()) = send_notification(&addr, Arc::clone(&witness)));
    let_assert!(Ok(()) = send_notification(&addr, (addr.clone(), Arc::clone(&witness))));

    drop(dispatcher);

    assert!(Arc::strong_count(&witness) == 1);
    assert!(addr.is_valid());
}

/// Sends to an address when it is dropped, as a message may that holds a guard of its sender.
struct SendsWhenDropped(Addr);

impl Drop for SendsWhenDropped {
    fn drop(&mut self) {
        let _ = send_notification(&self.0, ());
    }
}

/// A queue that dropped a message while it holds a lock would never return from this.
#[test]
fn a_message_may_send_to_its_own_queue_when_it_is_dropped() {
    let (done_tx, done_rx) = mpsc::channel();
    thread::spawn(move || {
        let mailbox = ActiveMailbox::new(1);
        let addr = mailbox.addr();
        let_assert!(Ok(()) = send_notification(&addr, SendsWhenDropped(addr.clone())));
        // Refused by the full queue and dropped by the send.
        let refused = send_notification(&addr, SendsWhenDropped(addr.clone()));
        let_assert!(Err(Error::QueueFull) = refused);
        // Left in the queue and dropped with the mailbox.
        drop(mailbox);
        let unreachable = send_notification(&addr, SendsWhenDropped(addr.clone()));
        let_assert!(Err(Error::AddrUnreachable) = unreachable);
        let _ = done_tx.send(());
    });

    let_assert!(Ok(()) = done_rx.recv_timeout(TIMEOUT));
}

#[test]
fn a_request_left_in_a_dispatcher_that_goes_is_answered() {
    let (dispatcher, addr) = idle_dispatcher(1);
    let mut requester = ActiveMailbox::new(1);
    // Without a timeout the request stays in the queue of the dispatcher.
    let_assert!(Err(Error::Timeout) = requester.request_for::<_, ()>(&addr, (), Duration::ZERO));

    drop(dispatcher);

    let_assert!(Ok(Message::Response(response)) = requester.wait_message_for(TIMEOUT));
    let_assert!(Err(status) = response.result);
    let_assert!(Error::ActorDisappeared = status.error);
}

#[test]
fn a_mailbox_of_size_zero_is_full_while_it_does_not_wait() {
    let mailbox = ActiveMailbox::new(0);

    let_assert!(Err(Error::QueueFull) = send_notification(&mailbox.addr(), ()));
}

/// A queue of size zero is a rendezvous: it has no room, and a receiver that waits takes the
/// message from the hand of the sender.
#[test]
fn a_mailbox_of_size_zero_takes_a_message_while_it_waits() {
    let mut mailbox = ActiveMailbox::new(0);
    let addr = mailbox.addr();
    let sender = thread::spawn(move || {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match send_notification(&addr, 7u8) {
                // The mailbox does not wait yet.
                Err(Error::QueueFull) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(1))
                }
                result => break result,
            }
        }
    });

    let_assert!(Ok(Message::Notification(notification)) = mailbox.wait_message_for(TIMEOUT));
    assert!(notification.data.downcast_ref::<u8>() == Some(&7));
    let_assert!(Ok(Ok(())) = sender.join());
}

/// An address is cloned for every message that is sent to it and a message is moved through
/// the queue: neither may grow unnoticed.
#[test]
fn an_address_and_a_message_keep_their_size() {
    assert!(size_of::<Addr>() <= 32);
    assert!(size_of::<Message>() <= 56);
}

fn is_shared_between_threads<T: Send + Sync + UnwindSafe + RefUnwindSafe>() {}
fn moves_to_another_thread<T: Send>() {}

/// What the compiler derives from the queue inside an address: a change of the queue that
/// takes one of these away breaks the code of a user.
#[test]
fn an_address_is_shared_between_threads_and_a_receiver_moves_to_another() {
    is_shared_between_threads::<Addr>();
    moves_to_another_thread::<ActiveMailbox>();
    moves_to_another_thread::<mpsc_dispatcher::Builder>();
}
