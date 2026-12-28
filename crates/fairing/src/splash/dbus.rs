// SPDX-FileCopyrightText: 2026 Mohamed Hammad <Mohamed.Hammad@SpacecraftSoftware.org>
// SPDX-License-Identifier: GPL-3.0-or-later
// Rust guideline compliant 2026-05-18

//! The systemd D-Bus client, on its own thread (FRN-SRS-012, FRN-SRS-016,
//! FRN-SRS-034, FRN-SRS-050).
//!
//! One thread connects, polls the manager every [`POLL_INTERVAL`] and sends
//! what it reads to the render loop as [`Event`]s. A connection attempt,
//! handshake included, is bounded by [`CONNECT_TIMEOUT`] and every call by
//! [`METHOD_TIMEOUT`], so a broker that accepts and never answers, or a
//! wedged PID 1, costs this thread a second at most before it reports and
//! retries, and the render loop nothing: the loop never waits on the channel,
//! and the 2 s degrade deadline (FRN-SRS-016) is the loop's own (FRN-SRS-037).
//!
//! `Progress` and `SystemState` are annotated `EmitsChangedSignal=false` by
//! systemd, so the proxies never cache properties: a cached value would never
//! be refreshed and the bar would freeze.
//!
//! Polling alone ties FRN-SRS-034's second to PID 1's answer time: a failure
//! shows within one poll interval plus the time of five calls. So a second
//! thread on the same connection subscribes to the manager's signals and
//! forwards, the moment each arrives, a change of `NFailedUnits`
//! (`PropertiesChanged`), a queued `rescue.target` or `emergency.target`
//! (`JobNew`) and, to name the unit, a job that ended `failed` or `timeout`
//! (`JobRemoved`). systemd sends a signal when the event happens, without
//! being asked, so a slow reply to a property read no longer delays the exit
//! (P-045). Only signals from the connection that owns
//! `org.freedesktop.systemd1` are taken.
//!
//! zbus 6 has no blocking API: each thread runs its calls in
//! [`zbus::block_on`], which drives the connection while the call lasts, and
//! zbus's helper thread keeps the connection read in between.
//!
//! The threads live until the process exits; the splash exits by returning
//! from `main`, which ends them.

use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::mpsc::{self, Receiver, Sender};
use std::task::Poll;
use std::time::Duration;

use futures_core::Stream;
use zbus::message::Type;
use zbus::proxy;
use zbus::proxy::CacheProperties;
use zbus::{
    Connection, MatchRule, Message, MessageStream, ObjectPath, OwnedObjectPath, OwnedVariant,
};

use crate::splash::events::{Event, Snapshot};

/// Bound on every method call and property read.
///
/// A healthy systemd answers in well under a millisecond; half a second is
/// generous for a loaded early boot and short enough that a failed unit is
/// still noticed within FRN-SRS-034's second.
pub const METHOD_TIMEOUT: Duration = Duration::from_millis(500);

/// Bound on one connection attempt: socket, authentication and `Hello`.
///
/// zbus bounds method calls but not the handshake: with the socket listening
/// and the broker not yet answering, a connect would otherwise wait for ever.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// Time between polls.
///
/// Four polls a second detect a failed unit or rescue mode well within the 1 s
/// FRN-SRS-034 allows, and feed the eased bar more often than it moves
/// visibly; each poll is four or five round trips of microseconds.
pub const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Pause between connection attempts while the bus is not up yet.
///
/// `dbus.socket` starts early in stage 2; a 100 ms retry finds it within a
/// frame or three of its appearing without spinning.
pub const RETRY_PAUSE: Duration = Duration::from_millis(100);

/// One row of `Manager.ListJobs`, D-Bus signature `(usssoo)`: job id, unit
/// name, job type, job state, job object path, unit object path.
type Job = (
    u32,
    String,
    String,
    String,
    OwnedObjectPath,
    OwnedObjectPath,
);

#[proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1"
)]
trait Manager {
    /// Job-queue progress, 0.0 to 1.0.
    #[zbus(property(emits_changed_signal = "false"))]
    fn progress(&self) -> zbus::Result<f64>;

    /// Units in the failed state.
    #[zbus(property, name = "NFailedUnits")]
    fn n_failed_units(&self) -> zbus::Result<u32>;

    /// `initializing`, `starting`, `running`, `degraded`, `maintenance`, `stopping`.
    #[zbus(property(emits_changed_signal = "false"))]
    fn system_state(&self) -> zbus::Result<String>;

    /// The job queue.
    fn list_jobs(&self) -> zbus::Result<Vec<Job>>;

    /// Asks the manager to send its job and unit signals to this client.
    fn subscribe(&self) -> zbus::Result<()>;
}

/// The manager's object path.
const MANAGER_PATH: &str = "/org/freedesktop/systemd1";

/// The manager's interface name.
const MANAGER_INTERFACE: &str = "org.freedesktop.systemd1.Manager";

/// The manager's bus name.
const MANAGER_SERVICE: &str = "org.freedesktop.systemd1";

/// Signals queued for the watcher before older ones are dropped. A boot
/// emits a few hundred job signals in all; the watcher reads each as it comes.
const SIGNAL_QUEUE: NonZeroUsize = match NonZeroUsize::new(256) {
    Some(queue) => queue,
    None => NonZeroUsize::MIN,
};

/// `JobRemoved` results that leave the job's unit failed.
const FAILED_RESULTS: [&str; 2] = ["failed", "timeout"];

/// Targets whose start means rescue or emergency mode.
const MAINTENANCE_TARGETS: [&str; 2] = ["rescue.target", "emergency.target"];

#[proxy(
    interface = "org.freedesktop.systemd1.Unit",
    default_service = "org.freedesktop.systemd1"
)]
trait Unit {
    /// The unit's description, as `systemctl status` shows it.
    #[zbus(property(emits_changed_signal = "const"))]
    fn description(&self) -> zbus::Result<String>;
}

/// The system bus socket, named outright.
///
/// `Builder::system()` would consult `DBUS_SYSTEM_BUS_ADDRESS`, an environment
/// input read behind the CLI's back; the splash runs as a system unit, where
/// the socket's path is fixed.
pub const SYSTEM_BUS: &str = "unix:path=/run/dbus/system_bus_socket";

/// systemd's private manager socket, which the client refuses.
///
/// zbus 5.19 panicked on the replies PID 1 sends over it, and the release
/// profile turns any panic into an abort of the whole splash. The refusal
/// stays with zbus 6: the system bus is the one transport the splash is
/// tested against on Bravais.
const PRIVATE_SOCKET: &str = "/run/systemd/private";

/// Checks a `--bus` value: `system`, `none`, or `unix:path=<absolute path>` of
/// a peer-to-peer endpoint (tests serve a fake manager this way).
///
/// systemd's private socket is refused by identity, not by spelling: a path
/// that names it through `//`, `.` or a symlink is the same file, and a
/// connection to it would abort the splash.
///
/// # Errors
///
/// Why the value cannot be used: another transport, a relative path, or
/// systemd's private socket.
pub fn check_bus(bus: &str) -> Result<(), String> {
    if bus == "system" || bus == "none" {
        return Ok(());
    }
    let path = bus
        .strip_prefix("unix:path=")
        .filter(|path| !path.is_empty() && !path.contains(','))
        .map(std::path::Path::new)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| format!("`{bus}` is not `system`, `none` or `unix:path=<absolute path>`"))?;
    if names_file(path, std::path::Path::new(PRIVATE_SOCKET)) {
        return Err(format!(
            "`{PRIVATE_SOCKET}` is not supported; use the system bus"
        ));
    }
    Ok(())
}

/// Whether `path` names `target`: the same file when both exist, the same
/// path once `.` and repeated separators are dropped otherwise.
fn names_file(path: &std::path::Path, target: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    if let (Ok(given), Ok(wanted)) = (std::fs::metadata(path), std::fs::metadata(target)) {
        return given.dev() == wanted.dev() && given.ino() == wanted.ino();
    }
    path.components().eq(target.components())
}

/// Starts the client for `bus` and returns its message channel.
///
/// `bus` is `system` for the system bus, or a peer-to-peer address that
/// [`check_bus`] accepted. If the thread cannot be started the channel simply
/// stays silent, which the loop treats as D-Bus being unavailable
/// (FRN-SRS-016).
#[must_use]
pub fn spawn(bus: &str) -> Receiver<Event> {
    let (tx, rx) = mpsc::channel();
    let bus = bus.to_owned();
    // A failure to spawn drops `tx`; the loop then degrades on its deadline.
    let _ = std::thread::Builder::new()
        .name("fairing-dbus".to_owned())
        .spawn(move || run(&bus, &tx));
    rx
}

/// Connects, polls until the connection fails, and starts over, until the
/// render loop has gone away.
fn run(bus: &str, tx: &Sender<Event>) {
    loop {
        let alive = match connect(bus) {
            Ok(connection) => tx.send(Event::Connected).is_ok() && poll(&connection, tx),
            Err(error) => tx.send(Event::Lost(error.to_string())).is_ok(),
        };
        if !alive {
            return;
        }
        std::thread::sleep(RETRY_PAUSE);
    }
}

fn connect(bus: &str) -> zbus::Result<Connection> {
    let builder = if bus == "system" {
        zbus::connection::Builder::address(SYSTEM_BUS)
    } else {
        zbus::connection::Builder::address(bus).p2p()
    };
    let pending = builder.method_timeout(METHOD_TIMEOUT).build();
    bounded(CONNECT_TIMEOUT, pending).unwrap_or_else(|| {
        Err(zbus::Error::Failure(format!(
            "no answer from the bus within {} s",
            CONNECT_TIMEOUT.as_secs()
        )))
    })
}

/// Runs `future` on this thread, in [`zbus::block_on`], until it completes or
/// `limit` passes.
///
/// A future still pending at the limit is dropped, which closes the socket of
/// a connection it was building, so nothing is left behind.
fn bounded<F: Future>(limit: Duration, future: F) -> Option<F::Output> {
    zbus::block_on(async move {
        let runtime = zruntime::SharedRuntime::current().ok()?;
        runtime.timeout(limit, future).await.ok()
    })
}

/// Polls until a call fails (returns `true`: reconnect) or the loop is gone
/// (returns `false`).
fn poll(connection: &Connection, tx: &Sender<Event>) -> bool {
    let manager = bounded(
        CONNECT_TIMEOUT,
        ManagerProxy::builder(connection)
            .cache_properties(CacheProperties::No)
            .build(),
    );
    let manager = match manager {
        Some(Ok(manager)) => manager,
        Some(Err(error)) => return tx.send(Event::Lost(error.to_string())).is_ok(),
        None => {
            return tx
                .send(Event::Lost("no answer from the bus".to_owned()))
                .is_ok();
        }
    };
    watch_signals(connection, &manager, tx);
    let mut jobs = JobOrder::default();
    let alive = loop {
        // Every call is bounded by METHOD_TIMEOUT already; the outer bound
        // only keeps a snapshot of several calls to one budget.
        let reading = bounded(
            METHOD_TIMEOUT * 6,
            snapshot(connection, &manager, &mut jobs),
        )
        .unwrap_or_else(|| {
            Err(zbus::Error::Failure(
                "no answer from the manager".to_owned(),
            ))
        });
        let event = match reading {
            Ok(snapshot) => Event::Snapshot(snapshot),
            Err(error) => break tx.send(Event::Lost(error.to_string())).is_ok(),
        };
        if tx.send(event).is_err() {
            break false;
        }
        std::thread::sleep(POLL_INTERVAL);
    };
    // The signal thread holds a clone of the connection and stops once it is
    // closed, so a reconnect never leaves a second watcher behind.
    let _closed = bounded(CONNECT_TIMEOUT, connection.clone().close());
    alive
}

/// Subscribes to the manager's signals and forwards those that end a boot
/// from a thread of their own, until the connection closes.
///
/// A manager that refuses the subscription leaves the polls to catch
/// failures, as before signals were read.
///
/// Implements: FRN-SRS-034
fn watch_signals(connection: &Connection, manager: &ManagerProxy<'_>, tx: &Sender<Event>) {
    let Ok(rule) = signal_rule(connection.is_bus()) else {
        return;
    };
    // The match is registered before the subscription, so no signal sent in
    // between is missed.
    let subscribed = bounded(
        CONNECT_TIMEOUT,
        MessageStream::for_match_rule(rule, connection, Some(SIGNAL_QUEUE)),
    );
    let Some(Ok(messages)) = subscribed else {
        return;
    };
    // On the bus, the daemon filters broadcasts by the well-known name, but a
    // signal sent to this connection directly passes every match rule and
    // zbus cannot compare a well-known sender itself: the owner's unique
    // name is what each signal is checked against. A bus that cannot name
    // the owner leaves the polls.
    let owner = if connection.is_bus() {
        let owner = bounded(METHOD_TIMEOUT * 2, async {
            let bus = zbus::fdo::DBusProxy::new(connection).await?;
            let name = zbus::names::BusName::try_from(MANAGER_SERVICE)?;
            bus.get_name_owner(name).await.map_err(zbus::Error::from)
        });
        match owner {
            Some(Ok(owner)) => Some(owner),
            Some(Err(_)) | None => return,
        }
    } else {
        None
    };
    if !matches!(
        bounded(METHOD_TIMEOUT * 2, manager.subscribe()),
        Some(Ok(()))
    ) {
        return;
    }
    let tx = tx.clone();
    let connection = connection.clone();
    // A failure to spawn leaves the polls, as for a refused subscription.
    let _ = std::thread::Builder::new()
        .name("fairing-dbus-signals".to_owned())
        .spawn(move || {
            zbus::block_on(forward_signals(
                &connection,
                messages,
                owner.as_deref().map(zbus::names::UniqueName::as_str),
                &tx,
            ));
        });
}

/// Sends the event of each manager signal from `owner` (any sender on a
/// peer-to-peer connection) until the connection closes or the loop is gone.
async fn forward_signals(
    connection: &Connection,
    mut messages: MessageStream,
    owner: Option<&str>,
    tx: &Sender<Event>,
) {
    let mut closed = std::pin::pin!(connection.closed());
    loop {
        let next = std::future::poll_fn(|cx| {
            if closed.as_mut().poll(cx).is_ready() {
                return Poll::Ready(None);
            }
            Pin::new(&mut messages).poll_next(cx)
        })
        .await;
        let Some(Ok(message)) = next else { return };
        let header = message.header();
        if let Some(owner) = owner
            && header.sender().map(zbus::names::UniqueName::as_str) != Some(owner)
        {
            continue;
        }
        if let Some(event) = signal_event(&message)
            && tx.send(event).is_err()
        {
            return;
        }
    }
}

/// Every signal of the manager object. On the system bus the daemon is asked
/// for systemd's broadcasts only; [`watch_signals`] also checks each sender.
fn signal_rule(bus: bool) -> zbus::Result<MatchRule<'static>> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .path(MANAGER_PATH);
    let rule = if bus {
        rule.sender(MANAGER_SERVICE)
    } else {
        rule
    };
    rule.build()
}

/// What one manager signal means to the splash, if anything.
fn signal_event(message: &Message) -> Option<Event> {
    let header = message.header();
    let member = header.member()?.as_str();
    let interface = header.interface()?.as_str();
    match (interface, member) {
        (MANAGER_INTERFACE, "JobRemoved") => {
            let (_id, _job, unit, result): (u32, ObjectPath<'_>, String, String) =
                message.body().deserialize().ok()?;
            FAILED_RESULTS
                .contains(&result.as_str())
                .then_some(Event::JobFailed(unit))
        }
        (MANAGER_INTERFACE, "JobNew") => {
            let (_id, _job, unit): (u32, ObjectPath<'_>, String) =
                message.body().deserialize().ok()?;
            MAINTENANCE_TARGETS
                .contains(&unit.as_str())
                .then_some(Event::MaintenanceQueued)
        }
        ("org.freedesktop.DBus.Properties", "PropertiesChanged") => {
            let (changed_interface, changed, _invalidated): (
                String,
                std::collections::HashMap<String, OwnedVariant>,
                Vec<String>,
            ) = message.body().deserialize().ok()?;
            if changed_interface != MANAGER_INTERFACE {
                return None;
            }
            let count = changed.get("NFailedUnits")?;
            u32::try_from(count).ok().map(Event::FailedUnits)
        }
        _ => None,
    }
}

/// When each job was first seen running, in polls.
///
/// systemd numbers a job when it is queued, not when it starts: the whole
/// boot transaction is queued at once, so a job's id says nothing about when
/// it began to run. Start order is what the client sees change between polls.
#[derive(Debug, Default)]
struct JobOrder {
    poll: u64,
    first_running: std::collections::HashMap<u32, u64>,
}

impl JobOrder {
    /// The running job that started most recently, from one `ListJobs` reply.
    ///
    /// Jobs that started in the same poll are told apart by id, which is as
    /// good as any order between them. Waiting jobs have not started and are
    /// never chosen.
    fn newest<'a>(&mut self, jobs: &'a [Job]) -> Option<&'a Job> {
        self.poll += 1;
        let poll = self.poll;
        let running: Vec<&Job> = jobs.iter().filter(|job| job.3 == "running").collect();
        self.first_running
            .retain(|id, _| running.iter().any(|job| job.0 == *id));
        for job in &running {
            self.first_running.entry(job.0).or_insert(poll);
        }
        running
            .into_iter()
            .max_by_key(|job| (self.first_running.get(&job.0).copied(), job.0))
    }
}

/// One reading of the manager, with the newest job's unit description.
async fn snapshot(
    connection: &Connection,
    manager: &ManagerProxy<'_>,
    order: &mut JobOrder,
) -> zbus::Result<Snapshot> {
    let progress = manager.progress().await?;
    let failed_units = manager.n_failed_units().await?;
    let system_state = manager.system_state().await?;
    let jobs = manager.list_jobs().await?;
    let job = match order.newest(&jobs) {
        Some(job) => {
            let unit = UnitProxy::builder(connection)
                .path(job.5.clone())
                .cache_properties(CacheProperties::No)
                .build()
                .await?;
            // A unit can vanish between ListJobs and the read; that is no reading of the job, not a lost bus.
            unit.description()
                .await
                .ok()
                .filter(|d| !d.trim().is_empty())
        }
        None => None,
    };
    Ok(Snapshot {
        progress,
        failed_units,
        system_state,
        job,
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::time::Instant;

    use std::borrow::Cow;
    use std::collections::HashMap;

    use zbus::Variant;
    use zbus::connection;
    use zbus::fdo::Properties;
    use zbus::names::InterfaceName;
    use zbus::object_server::SignalEmitter;
    use zbus::{Guid, interface};

    use super::*;
    const UDEV_PATH: &str = "/org/freedesktop/systemd1/unit/systemd_2dudevd_2eservice";
    const NETWORK_PATH: &str = "/org/freedesktop/systemd1/unit/network_2etarget";

    struct FakeManager {
        progress: f64,
        failed: u32,
        state: &'static str,
        /// Whether `Subscribe` is answered with a burst of signals.
        signals: bool,
    }

    #[interface(name = "org.freedesktop.systemd1.Manager")]
    impl FakeManager {
        #[zbus(property(emits_changed_signal = "false"))]
        fn progress(&self) -> f64 {
            self.progress
        }

        #[zbus(property, name = "NFailedUnits")]
        fn n_failed_units(&self) -> u32 {
            self.failed
        }

        #[zbus(property(emits_changed_signal = "false"))]
        fn system_state(&self) -> String {
            self.state.to_owned()
        }

        #[expect(clippy::unused_self, reason = "zbus interface methods take `&self`")]
        fn list_jobs(&self) -> Vec<Job> {
            let job = |id: u32, state: &str, path: &str| {
                (
                    id,
                    "unit".to_owned(),
                    "start".to_owned(),
                    state.to_owned(),
                    OwnedObjectPath::try_from(format!("/org/freedesktop/systemd1/job/{id}"))
                        .unwrap_or_else(|e| panic!("{e}")),
                    OwnedObjectPath::try_from(path).unwrap_or_else(|e| panic!("{e}")),
                )
            };
            vec![
                job(17, "running", UDEV_PATH),
                job(23, "waiting", NETWORK_PATH),
            ]
        }

        /// Sends what a boot that goes wrong sends, then answers.
        async fn subscribe(
            &self,
            #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        ) -> zbus::fdo::Result<()> {
            if !self.signals {
                return Ok(());
            }
            let job = ObjectPath::from_static_str_unchecked("/org/freedesktop/systemd1/job/40");
            Self::job_removed(&emitter, 40, job.clone(), "fine.service", "done").await?;
            Self::job_removed(&emitter, 41, job.clone(), "skipped.service", "dependency").await?;
            Self::job_removed(&emitter, 42, job.clone(), "nginx.service", "failed").await?;
            Self::job_new(&emitter, 43, job.clone(), "multi-user.target").await?;
            Self::job_new(&emitter, 44, job, "emergency.target").await?;
            let mut changed = HashMap::new();
            changed.insert("NFailedUnits", Variant::U32(3));
            Properties::properties_changed(
                &emitter,
                InterfaceName::from_static_str_unchecked(MANAGER_INTERFACE),
                changed,
                Cow::Borrowed(&[]),
            )
            .await?;
            Ok(())
        }

        #[zbus(signal)]
        async fn job_removed(
            emitter: &SignalEmitter<'_>,
            id: u32,
            job: ObjectPath<'_>,
            unit: &str,
            result: &str,
        ) -> zbus::Result<()>;

        #[zbus(signal)]
        async fn job_new(
            emitter: &SignalEmitter<'_>,
            id: u32,
            job: ObjectPath<'_>,
            unit: &str,
        ) -> zbus::Result<()>;
    }

    struct FakeUnit(&'static str);

    #[interface(name = "org.freedesktop.systemd1.Unit")]
    impl FakeUnit {
        #[zbus(property(emits_changed_signal = "const"))]
        fn description(&self) -> String {
            self.0.to_owned()
        }
    }

    /// Serves a fake manager on a listening socket in `dir`; returns its address.
    fn serve(dir: &std::path::Path, failed: u32, state: &'static str, signals: bool) -> String {
        let path = dir.join("systemd");
        let listener = UnixListener::bind(&path).unwrap_or_else(|e| panic!("{e}"));
        std::thread::spawn(move || {
            // One peer per test; the connection lives as long as the thread.
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            // The fake runs inside block_on for as long as it serves, so its
            // own thread answers every call.
            zbus::block_on(async move {
                let served = connection::Builder::unix_stream(stream)
                    .p2p()
                    .server(Guid::generate())
                    .serve_at(
                        MANAGER_PATH,
                        FakeManager {
                            progress: 0.42,
                            failed,
                            state,
                            signals,
                        },
                    )
                    .serve_at(UDEV_PATH, FakeUnit("Rule-based Manager for Device Events"))
                    .serve_at(NETWORK_PATH, FakeUnit("Network"))
                    .build()
                    .await;
                if let Ok(connection) = served
                    && let Ok(runtime) = zruntime::SharedRuntime::current()
                {
                    let _ = runtime
                        .timeout(Duration::from_secs(30), connection.closed())
                        .await;
                }
            });
        });
        format!("unix:path={}", path.display())
    }

    fn first_snapshot(rx: &Receiver<Event>) -> Snapshot {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Event::Snapshot(snapshot)) = rx.recv_timeout(Duration::from_secs(1)) {
                return snapshot;
            }
        }
        panic!("no snapshot within 10 s");
    }

    #[test]
    fn reads_progress_failures_state_and_the_running_job() {
        // Verifies: FRN-SRS-012, FRN-SRS-050
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let rx = spawn(&serve(dir.path(), 2, "degraded", false));
        let snapshot = first_snapshot(&rx);
        assert!((snapshot.progress - 0.42).abs() < f64::EPSILON);
        assert_eq!(snapshot.failed_units, 2);
        assert_eq!(snapshot.system_state, "degraded");
        assert_eq!(
            snapshot.job.as_deref(),
            Some("Rule-based Manager for Device Events"),
            "the running job, not the newer waiting one"
        );
    }

    #[test]
    fn failures_arrive_as_signals_without_waiting_for_a_poll() {
        // Verifies: FRN-SRS-034
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let rx = spawn(&serve(dir.path(), 1, "starting", true));
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut signalled = Vec::new();
        while signalled.len() < 3 && Instant::now() < deadline {
            if let Ok(
                event @ (Event::JobFailed(_) | Event::MaintenanceQueued | Event::FailedUnits(_)),
            ) = rx.recv_timeout(Duration::from_secs(1))
            {
                signalled.push(event);
            }
        }
        // Only the failed job, only the emergency target, in the order sent.
        assert_eq!(
            signalled,
            [
                Event::JobFailed("nginx.service".to_owned()),
                Event::MaintenanceQueued,
                Event::FailedUnits(3),
            ]
        );
    }

    #[test]
    fn foreign_signals_are_not_systemds() {
        let bus = signal_rule(true).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            bus.sender().map(zbus::names::BusName::as_str),
            Some(MANAGER_SERVICE)
        );
        let p2p = signal_rule(false).unwrap_or_else(|e| panic!("{e}"));
        assert!(
            p2p.sender().is_none(),
            "a peer-to-peer message has no sender"
        );
        assert!(p2p.to_string().contains(MANAGER_PATH), "{p2p}");
    }

    #[test]
    fn an_absent_bus_is_reported_and_retried() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let address = format!("unix:path={}", dir.path().join("nobody").display());
        let rx = spawn(&address);
        let started = Instant::now();
        let mut lost = 0;
        while lost < 2 {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Event::Lost(_)) => lost += 1,
                Ok(other) => panic!("unexpected {other:?}"),
                Err(e) => panic!("{e}"),
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn bus_values_are_checked_before_any_thread_starts() {
        for good in ["system", "none", "unix:path=/tmp/fake-manager"] {
            assert_eq!(check_bus(good), Ok(()), "{good}");
        }
        let private = check_bus("unix:path=/run/systemd/private")
            .err()
            .unwrap_or_default();
        assert!(private.contains("not supported"), "{private}");
        assert!(check_bus("not an address").is_err());
    }

    #[test]
    fn a_bus_that_never_answers_is_given_up_on_and_retried() {
        // Verifies: FRN-SRS-037
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("silent");
        let listener = UnixListener::bind(&path).unwrap_or_else(|e| panic!("{e}"));
        // Accept every connection and hold it open without a word.
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming().flatten() {
                held.push(stream);
            }
        });
        let rx = spawn(&format!("unix:path={}", path.display()));
        let started = Instant::now();
        let mut lost = 0;
        while lost < 2 {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Event::Lost(_)) => lost += 1,
                Ok(other) => panic!("unexpected {other:?}"),
                Err(e) => panic!("{e}"),
            }
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed < CONNECT_TIMEOUT * 2 + Duration::from_secs(1),
            "{elapsed:?}"
        );
    }

    fn job(id: u32, state: &str) -> Job {
        let path = OwnedObjectPath::try_from(format!("/org/freedesktop/systemd1/job/{id}"))
            .unwrap_or_else(|e| panic!("{e}"));
        (
            id,
            format!("unit{id}.service"),
            "start".to_owned(),
            state.to_owned(),
            path.clone(),
            path,
        )
    }

    #[test]
    fn the_newest_job_is_the_last_to_start_running_not_the_highest_id() {
        // Verifies: FRN-SRS-050
        let mut order = JobOrder::default();
        // Job 300 runs first; job 120 starts a poll later.
        let first = [job(300, "running"), job(120, "waiting")];
        assert_eq!(order.newest(&first).map(|j| j.0), Some(300));
        let second = [job(300, "running"), job(120, "running")];
        assert_eq!(order.newest(&second).map(|j| j.0), Some(120));
        // 120 finishes; 300 is still the one running.
        let third = [job(300, "running")];
        assert_eq!(order.newest(&third).map(|j| j.0), Some(300));
        // Only waiting jobs: nothing has started, nothing is shown.
        assert_eq!(order.newest(&[job(400, "waiting")]).map(|j| j.0), None);
    }

    #[test]
    fn an_address_with_more_than_a_path_is_refused() {
        assert!(check_bus("unix:path=/tmp/manager,guid=0123").is_err());
        assert!(check_bus("unix:path=").is_err());
    }

    #[test]
    fn a_job_that_stops_and_runs_again_is_new_again() {
        let mut order = JobOrder::default();
        assert_eq!(order.newest(&[job(7, "running")]).map(|j| j.0), Some(7));
        assert_eq!(order.newest(&[job(5, "running")]).map(|j| j.0), Some(5));
        // 7 stopped running a poll ago; running again, it started last.
        let both = [job(5, "running"), job(7, "running")];
        assert_eq!(order.newest(&both).map(|j| j.0), Some(7));
        let both = [job(9, "running"), job(5, "running")];
        assert_eq!(order.newest(&both).map(|j| j.0), Some(9));
    }

    #[test]
    fn the_private_socket_is_refused_however_it_is_spelt() {
        for spelling in [
            "unix:path=/run/systemd/private",
            "unix:path=/run/systemd//private",
            "unix:path=/run//systemd/./private",
        ] {
            assert!(check_bus(spelling).is_err(), "{spelling}");
        }
        assert!(
            check_bus("unix:path=run/systemd/private").is_err(),
            "relative"
        );
        assert!(
            check_bus("unixexec:path=/bin/true").is_err(),
            "other transports"
        );
        // A symlink to a socket is the socket.
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let socket = dir.path().join("manager");
        let _listener = UnixListener::bind(&socket).unwrap_or_else(|e| panic!("{e}"));
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&socket, &link).unwrap_or_else(|e| panic!("{e}"));
        assert!(names_file(&link, &socket));
        assert!(!names_file(&socket, dir.path()));
        assert!(names_file(
            std::path::Path::new("/nonexistent//dir/./socket"),
            std::path::Path::new("/nonexistent/dir/socket")
        ));
    }
}
