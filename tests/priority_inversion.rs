//! How long a thread at a real-time priority waits for a time-shared thread on the other side
//! of a queue, in the two directions: a dispatcher that receives, and a thread that sends.
//! See issue #14.
//!
//! The tests are ignored by default. They need Linux, the right to round-robin priority 6
//! (`CAP_SYS_NICE`, or a limit of at least 6 in `ulimit -r`), four processors and twenty
//! minutes each:
//!
//! ```text
//! cargo test --release --test priority_inversion -- --ignored --nocapture
//! ```
//!
//! `RTACTOR_TEST_SECS` sets another length than twenty minutes. A wait of a millisecond is
//! rare: a short run that passes shows little.
//!
//! Around the threads that are measured, each test runs what makes such a wait long:
//! - real-time threads that compute for 150 µs every half millisecond, as the other real-time
//!   threads of an application do: they stop a time-shared thread wherever it is;
//! - a time-shared thread that computes without a pause on every processor: no processor is
//!   idle and takes over a thread that was stopped.

#![cfg(target_os = "linux")]

use rtactor::dispatcher::SyncAccessor;
use rtactor::{
    mpsc_dispatcher, send_notification, ActiveMailbox, Addr, Behavior, Error, Message,
    ProcessContext,
};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::{self, Scope};
use std::time::{Duration, Instant};

/// What a thread at a real-time priority may wait for a time-shared one.
const LIMIT: Duration = Duration::from_millis(1);
const DEFAULT_LENGTH: Duration = Duration::from_secs(20 * 60);
/// The threads start in the first seconds: nothing is counted in them.
const WARM_UP: Duration = Duration::from_secs(2);
const TIMEOUT: Duration = Duration::from_secs(60);

const QUEUE_SIZE: usize = 100;
const REAL_TIME: Scheduling = Scheduling::RoundRobin(5);
const TICK: Duration = Duration::from_millis(1);

const NOISE_THREADS: usize = 6;
const NOISE_TOP_PRIORITY: i32 = 6;
const NOISE_PAUSE: Duration = Duration::from_micros(500);
const NOISE_COMPUTES: Duration = Duration::from_micros(150);

const REQUESTERS: u32 = 50;
const REQUEST_BURST: usize = 3;
const REQUEST_PAUSE: Duration = Duration::from_millis(100);

const FLOOD_BURST: usize = 20;
const FLOOD_PAUSE: Duration = Duration::from_micros(100);

/// The tests load every processor: one at a time.
static ALONE: Mutex<()> = Mutex::new(());

fn alone() -> MutexGuard<'static, ()> {
    ALONE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn test_length() -> Duration {
    match std::env::var("RTACTOR_TEST_SECS") {
        Ok(seconds) => Duration::from_secs(seconds.parse().expect("RTACTOR_TEST_SECS in seconds")),
        Err(_) => DEFAULT_LENGTH,
    }
}

#[derive(Clone, Copy)]
enum Scheduling {
    TimeShared,
    RoundRobin(i32),
}

/// Gives the calling thread its scheduling: a thread starts time-shared.
fn schedule(scheduling: Scheduling) {
    let Scheduling::RoundRobin(priority) = scheduling else {
        return;
    };
    // SAFETY: `sched_param` is plain integers, for which zero is a value.
    let mut param: libc::sched_param = unsafe { std::mem::zeroed() };
    param.sched_priority = priority;
    // SAFETY: the calling thread, and a parameter that lives for the call.
    let result =
        unsafe { libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_RR, &param) };
    assert!(
        result == 0,
        "round-robin priority {priority}: {}",
        std::io::Error::from_raw_os_error(result)
    );
}

fn require_real_time_priorities() {
    thread::spawn(|| schedule(Scheduling::RoundRobin(NOISE_TOP_PRIORITY)))
        .join()
        .expect("the right to real-time priorities: CAP_SYS_NICE or `ulimit -r`");
}

/// The durations of one kind that one thread saw.
#[derive(Clone, Copy, Debug, Default)]
struct Durations {
    count: u64,
    longest: Duration,
    over_limit: u64,
}

impl Durations {
    fn add(&mut self, duration: Duration) {
        self.count += 1;
        self.longest = self.longest.max(duration);
        self.over_limit += u64::from(duration > LIMIT);
    }
}

struct Tick {
    sent: Instant,
}

/// A request for how late the ticks were.
struct Report;

/// A request of a time-shared requester.
struct Ask;

/// A notification of the time-shared flood.
struct Flood;

/// Measures how late the ticks arrive and answers every request.
struct TickReceiver {
    count_from: Instant,
    lateness: Durations,
}

impl Behavior for TickReceiver {
    fn process_message(&mut self, context: &mut ProcessContext, msg: &Message) {
        match msg {
            Message::Notification(notification) => {
                if let Some(tick) = notification.data.downcast_ref::<Tick>() {
                    if tick.sent >= self.count_from {
                        self.lateness.add(tick.sent.elapsed());
                    }
                }
            }
            Message::Request(request) if request.data.is::<Report>() => {
                context.send_response(request, self.lateness)
            }
            Message::Request(request) => context.send_response(request, ()),
            Message::Response(_) => {}
        }
    }
}

/// The dispatcher of a test and the flag that stops its threads, however the test ends.
struct Running<'a> {
    stop: &'a AtomicBool,
    dispatcher: SyncAccessor,
}

impl<'a> Running<'a> {
    fn new<'scope>(
        scope: &'scope Scope<'scope, '_>,
        stop: &'a AtomicBool,
        dispatcher: Scheduling,
    ) -> Self {
        let builder = mpsc_dispatcher::Builder::new(QUEUE_SIZE);
        let accessor = builder.to_accessor();
        scope.spawn(move || {
            schedule(dispatcher);
            builder.build().process()
        });
        Self {
            stop,
            dispatcher: accessor,
        }
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // A full queue refuses the request: it empties once the senders have stopped.
        while let Err(Error::QueueFull) = self.dispatcher.stop_dispatcher(TIMEOUT) {
            thread::sleep(TICK);
        }
    }
}

fn spawn_noise<'scope, 'env>(scope: &'scope Scope<'scope, 'env>, stop: &'env AtomicBool) {
    for index in 0..NOISE_THREADS {
        scope.spawn(move || {
            schedule(Scheduling::RoundRobin(
                NOISE_TOP_PRIORITY - (index % 2) as i32,
            ));
            while !stop.load(Ordering::Relaxed) {
                // Each at its own period: they do not stay in step.
                thread::sleep(NOISE_PAUSE + Duration::from_micros(37 * index as u64));
                let until = Instant::now() + NOISE_COMPUTES;
                while Instant::now() < until {
                    std::hint::spin_loop();
                }
            }
        });
    }
}

fn spawn_load<'scope, 'env>(scope: &'scope Scope<'scope, 'env>, stop: &'env AtomicBool) {
    let processors = thread::available_parallelism().map_or(4, NonZeroUsize::get);
    for _ in 0..processors {
        scope.spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                std::hint::spin_loop();
            }
        });
    }
}

#[derive(Debug, Default)]
struct Ticker {
    sends: Durations,
    refused: u64,
}

/// At a real-time priority, sends a tick every millisecond and measures each send.
fn send_ticks(dst: &Addr, stop: &AtomicBool, count_from: Instant) -> Ticker {
    schedule(REAL_TIME);
    let mut ticker = Ticker::default();
    while !stop.load(Ordering::Relaxed) {
        let before = Instant::now();
        let result = send_notification(dst, Tick { sent: before });
        let lasted = before.elapsed();
        if before >= count_from {
            ticker.sends.add(lasted);
            ticker.refused += u64::from(result.is_err());
        }
        thread::sleep(TICK);
    }
    ticker
}

/// Time-shared, sends bursts of requests and waits for the answer of each.
fn send_requests(dst: &Addr, stop: &AtomicBool, index: u32) {
    let mut mailbox = ActiveMailbox::new(16);
    // Spread the requesters over the pause.
    thread::sleep(REQUEST_PAUSE * index / REQUESTERS);
    while !stop.load(Ordering::Relaxed) {
        for _ in 0..REQUEST_BURST {
            // A dispatcher that is held up has a full queue and answers late: not what is
            // measured here.
            let _ = mailbox.request_for::<_, ()>(dst, Ask, Duration::from_secs(1));
        }
        thread::sleep(REQUEST_PAUSE);
    }
}

/// Time-shared, keeps the dispatcher busy.
fn send_flood(dst: &Addr, stop: &AtomicBool) {
    while !stop.load(Ordering::Relaxed) {
        for _ in 0..FLOOD_BURST {
            let _ = send_notification(dst, Flood);
        }
        thread::sleep(FLOOD_PAUSE);
    }
}

fn lateness_of_the_ticks(receiver: &Addr) -> Durations {
    let mut mailbox = ActiveMailbox::new(1);
    loop {
        match mailbox.request_for::<_, Durations>(receiver, Report, TIMEOUT) {
            // The senders have stopped and the queue empties.
            Err(Error::QueueFull) => thread::sleep(TICK),
            result => break result.expect("the lateness of the ticks"),
        }
    }
}

/// A dispatcher at a real-time priority gets a tick every millisecond from a thread at the
/// same priority, and requests from time-shared threads. No tick may be late because a
/// time-shared thread was stopped in the middle of a send.
#[test]
#[ignore = "needs real-time priorities, four processors and twenty minutes"]
fn a_real_time_dispatcher_does_not_wait_for_a_time_shared_sender() {
    let _alone = alone();
    require_real_time_priorities();
    let stop = AtomicBool::new(false);
    let stop = &stop;
    let count_from = Instant::now() + WARM_UP;

    let (lateness, ticker) = thread::scope(|scope| {
        let mut running = Running::new(scope, stop, REAL_TIME);
        let receiver = running.dispatcher.register_reactive_unwrap(TickReceiver {
            count_from,
            lateness: Durations::default(),
        });
        spawn_noise(scope, stop);
        spawn_load(scope, stop);
        let requesters: Vec<_> = (0..REQUESTERS)
            .map(|index| {
                let receiver = receiver.clone();
                scope.spawn(move || send_requests(&receiver, stop, index))
            })
            .collect();
        let ticker = {
            let receiver = receiver.clone();
            scope.spawn(move || send_ticks(&receiver, stop, count_from))
        };

        thread::sleep(WARM_UP + test_length());
        stop.store(true, Ordering::Relaxed);
        let ticker = ticker.join().unwrap();
        for requester in requesters {
            requester.join().unwrap();
        }
        (lateness_of_the_ticks(&receiver), ticker)
    });

    println!("ticks at the real-time dispatcher: {lateness:?}");
    println!("sends of the real-time ticker: {ticker:?}");
    assert!(
        lateness.longest < LIMIT,
        "a tick was {:?} late: {lateness:?}",
        lateness.longest
    );
}

/// A thread at a real-time priority sends a tick every millisecond to a time-shared
/// dispatcher that a time-shared thread keeps busy. No send may wait because the dispatcher
/// was stopped in the middle of a receive.
#[test]
#[ignore = "needs real-time priorities, four processors and twenty minutes"]
fn a_real_time_sender_does_not_wait_for_a_time_shared_dispatcher() {
    let _alone = alone();
    require_real_time_priorities();
    let stop = AtomicBool::new(false);
    let stop = &stop;
    let count_from = Instant::now() + WARM_UP;

    let ticker = thread::scope(|scope| {
        let mut running = Running::new(scope, stop, Scheduling::TimeShared);
        let receiver = running.dispatcher.register_reactive_unwrap(TickReceiver {
            count_from,
            lateness: Durations::default(),
        });
        spawn_noise(scope, stop);
        spawn_load(scope, stop);
        let flood = {
            let receiver = receiver.clone();
            scope.spawn(move || send_flood(&receiver, stop))
        };
        let ticker = scope.spawn(move || send_ticks(&receiver, stop, count_from));

        thread::sleep(WARM_UP + test_length());
        stop.store(true, Ordering::Relaxed);
        flood.join().unwrap();
        ticker.join().unwrap()
    });

    println!("sends of the real-time ticker: {ticker:?}");
    assert!(
        ticker.sends.longest < LIMIT,
        "a send lasted {:?}: {ticker:?}",
        ticker.sends.longest
    );
}
