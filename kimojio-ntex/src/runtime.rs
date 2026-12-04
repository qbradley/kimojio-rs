use std::cell::Cell;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::pin::{Pin, pin};
use std::task::{Context, Poll, Waker};
use std::time::Instant;
use std::{any::Any, io, panic};

use kimojio::{
    configuration::{Configuration, ExitBehavior},
    operations,
};
use ntex_io_uring::{IoUring, Probe};
use ntex_rt::{BlockFuture, Driver, Notify, PollResult, Runner};
use rustix::event::{EventfdFlags, eventfd};

// Let socket tasks and the handlers they wake queue their I/O in one turn.
const TASK_POLLS_PER_TURN: usize = 128;

/// ntex runner that prefers Kimojio for network I/O on Linux.
///
/// The runner keeps ntex's native scheduler. If Kimojio cannot initialize,
/// the runner uses ntex's default reactor.
#[derive(Clone, Copy, Debug, Default)]
pub struct Runtime;

impl Runner for Runtime {
    fn block_on(&self, future: BlockFuture) -> Result<(), Box<dyn Any + Send>> {
        let (mut runtime, driver, notify) = match setup() {
            Ok(run) => run,
            Err(error) => {
                log::info!("Kimojio is not available, using the native ntex reactor: {error}");
                return ntex_net::DefaultRuntime.block_on(future);
            }
        };
        log::info!("Starting Kimojio reactor");
        runtime
            .block_on(async move {
                ntex_net::with_reactor(&driver, || {
                    // The native runtime cancels its tasks before Kimojio closes the ring.
                    ntex_rt::Runtime::builder()
                        .event_interval(TASK_POLLS_PER_TURN)
                        .build(Box::new(notify))
                        .block_on(future, &*driver);
                });
            })
            .unwrap_or_else(|| Err(Box::new("Kimojio stopped before ntex completed")))
    }
}

fn setup() -> io::Result<(kimojio::Runtime, Box<dyn ntex_net::Reactor>, Notifier)> {
    let event = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?;
    let notify = Notifier(event.try_clone()?);
    // Kimojio 0.19 has no fallible constructor. Probe both rings before
    // construction so restricted kernels take the native fallback.
    IoUring::new(1)?
        .submitter()
        .register_probe(&mut Probe::new())?;
    let polled: IoUring = IoUring::builder().setup_iopoll().build(1)?;
    drop(polled);
    let runtime = panic::catch_unwind(|| {
        let cfg = Configuration::new().set_exit_behavior(ExitBehavior::WhenMainTaskCompletes);
        kimojio::Runtime::new(0, cfg)
    })
    .map_err(|_| io::Error::other("cannot initialize Kimojio"))?;
    let driver = Reactor {
        event,
        notify_fd: notify.0.as_raw_fd(),
    };
    Ok((runtime, Box::new(driver), notify))
}

pub(crate) struct Reactor {
    event: OwnedFd,
    notify_fd: RawFd,
}

impl Driver for Reactor {
    fn handle(&self) -> Box<dyn Notify> {
        Box::new(Notifier(
            self.event
                .try_clone()
                .expect("cannot clone reactor eventfd"),
        ))
    }

    fn run(&self, rt: &ntex_rt::Runtime) -> io::Result<()> {
        let local = LocalNotify {
            fd: self.notify_fd,
            pending: Cell::new(false),
        };
        CURRENT_NOTIFY.set(&local, || drive(rt, &self.event, &local.pending))
    }
}

scoped_tls::scoped_thread_local!(static CURRENT_NOTIFY: LocalNotify);

struct LocalNotify {
    fd: RawFd,
    pending: Cell<bool>,
}

#[derive(Debug)]
struct Notifier(OwnedFd);

impl Notify for Notifier {
    fn notify(&self) -> io::Result<()> {
        if CURRENT_NOTIFY.is_set()
            && CURRENT_NOTIFY.with(|local| {
                if local.fd == self.0.as_raw_fd() {
                    local.pending.set(true);
                    true
                } else {
                    false
                }
            })
        {
            return Ok(());
        }
        match rustix::io::write(&self.0, &1u64.to_ne_bytes()) {
            Ok(_) | Err(rustix::io::Errno::AGAIN) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

fn drive(rt: &ntex_rt::Runtime, event: &OwnedFd, notified: &Cell<bool>) -> io::Result<()> {
    let mut counter = [0; size_of::<u64>()];
    let mut timer = None;
    let cx = &mut Context::from_waker(Waker::noop());
    loop {
        let mut wakeup = pin!(operations::read(event, &mut counter));
        loop {
            if let Poll::Ready(result) = wakeup.as_mut().poll(cx) {
                result?;
                break;
            }
            notified.set(false);
            rt.awake();
            let wait = match rt.poll() {
                PollResult::Ready => return Ok(()),
                PollResult::PollAgain => false,
                PollResult::Pending(_) => {
                    let elapsed = poll_timer(&mut timer, rt.next_deadline(), cx)?;
                    !elapsed && !notified.get()
                }
            };
            operations::drive_io(wait);
        }
    }
}

fn poll_timer(
    timer: &mut Option<(Instant, operations::SleepFuture<'static>)>,
    deadline: Option<Instant>,
    cx: &mut Context<'_>,
) -> io::Result<bool> {
    if deadline != timer.as_ref().map(|(at, _)| *at) {
        *timer = deadline.map(|at| (at, operations::sleep_until(at)));
    }
    if let Some((_, sleep)) = timer
        && let Poll::Ready(result) = Pin::new(sleep).poll(cx)
    {
        *timer = None;
        result?;
        return Ok(true);
    }
    Ok(false)
}
