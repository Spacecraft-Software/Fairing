// SPDX-FileCopyrightText: 2026 Mohamed Hammad <Mohamed.Hammad@SpacecraftSoftware.org>
// SPDX-License-Identifier: GPL-3.0-or-later
// Rust guideline compliant 2026-05-18

//! The splash loop: one thread, one frame per tick, nothing that blocks.
//!
//! Each tick reads the boot clock, drains the systemd channel, looks for the
//! cache file, moves the bar toward the progress model's target and presents
//! one frame; then it waits for the next 30 Hz deadline. Every input is a
//! non-blocking read, so the loop notices SIGTERM within one tick and a failed
//! unit within one D-Bus poll, and the only sleep is the frame pacing
//! (FRN-SRS-033, FRN-SRS-034, FRN-SRS-037).
//!
//! The password agent is one more input: each tick it drains the question
//! directory and the keyboards, and the open question is drawn into the same
//! frame (FRN-SRS-020, FRN-SRS-021). While it is up, `/run/fairing/agent`
//! exists, and systemd's console agent stands aside for as long as it does.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use fairing_askpass::agent::{Activity, Agent};
use fairing_askpass::input::Keyboards;
use fairing_askpass::watch::monotonic_us;
use fairing_render::{
    BackendKind, Cadence, Choice, Compositor, EchoText, Field, Frame, NoBackend, Opened, Palette,
    Presenter, PresenterConfig, PromptView, RenderErrorKind, Scene, Size, TextConsole, open,
};
use fairing_theme::{CompiledTheme, Role, Selection, ShutdownAction};
use serde::Serialize;

use crate::diagnostic::{Diagnostic, Priority, Severity};
use crate::splash::clock::BootClock;
use crate::splash::console::{Sink, TextTarget};
use crate::splash::events::{Event, Snapshot};
use crate::splash::keys::{Nav, Navigation};
use crate::splash::notify::Notifier;
use crate::splash::overlay::Overlay;
use crate::splash::progress::{Bar, Inputs, Stage, target};
use crate::splash::state::{
    DURATIONS_FILE, Durations, FINISHED_MARKER, HANDOFF_FILE, HANDOFF_MARKER, Handoff,
    read_durations, read_handoff, write_durations, write_handoff,
};
use crate::splash::switch_root::{HELD_MARKER, Held, HoldPaths, is_mount_point};

/// How long stage 2 waits for D-Bus before driving the bar from the cache
/// (FRN-SRS-016).
pub const DBUS_DEADLINE: Duration = Duration::from_secs(2);

/// How often a missing cache file is looked for again.
///
/// In the initrd the file appears when the root is mounted at `/sysroot`; in
/// stage 2 when `/var` is. A stat a second costs nothing measurable.
pub const CACHE_RETRY: Duration = Duration::from_secs(1);

/// Frames per second while booting (FRN-SRS-005).
pub const SPLASH_HZ: u32 = 30;

/// How long the display may stay mid-flip before the splash gives up on it.
///
/// A flip that has not completed by the next frame stays in flight, and the
/// frames presented until it lands are dropped: a busy boot can hold the
/// kernel's commit work that long. A display that has not completed a flip for
/// this long has failed. The bound sits inside the 5 s of FRN-SRS-037.
pub const FLIP_STALL_LIMIT: Duration = Duration::from_secs(2);

/// How long a password prompt may go undrawn because the output is lost
/// before the splash steps aside, so the question is not answered blind:
/// longer than a simpledrm-to-native swap, short of a user typing.
pub const BLIND_PROMPT_LIMIT: Duration = Duration::from_secs(2);

/// How long a failed-unit count from systemd's signals must stay above the
/// baseline before it ends the splash: a service restarted after a failed
/// start is counted failed for an instant. Signal, settle and one frame stay
/// well inside FRN-SRS-034's second.
pub const SIGNAL_SETTLE: Duration = Duration::from_millis(200);

/// The file in the runtime directory that exists while the password agent
/// is up; systemd's console agent is conditioned on its absence.
pub const AGENT_FLAG: &str = "agent";

/// What the prompt says when a question repeats one just answered
/// (FRN-SRS-029).
pub const REJECTED_NOTICE: &str = "Not accepted. Please try again.";

/// Where the password agent finds questions and keyboards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPaths {
    /// `/run/systemd/ask-password`.
    pub ask_dir: PathBuf,
    /// `/sys/class/input`.
    pub input_sysfs: PathBuf,
    /// `/dev/input`.
    pub input_dev: PathBuf,
}

/// What the journal overlay reads: keyboards, without a grab, and the
/// journal through journalctl (FRN-SRS-060).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayPaths {
    /// `/sys/class/input`.
    pub input_sysfs: PathBuf,
    /// `/dev/input`.
    pub input_dev: PathBuf,
    /// `journalctl`.
    pub journalctl: PathBuf,
}

/// Where the splash reads and writes its files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// `/run/fairing`: the switch-root handoff.
    pub runtime: PathBuf,
    /// `/var/lib/fairing`: the duration cache, as stage 2 sees it.
    pub state: PathBuf,
    /// `/sysroot/var/lib/fairing`: the duration cache, as the initrd sees it.
    pub sysroot_state: PathBuf,
}

/// Everything decided before the loop starts.
#[derive(Debug)]
pub struct Plan {
    /// Which instance this is.
    pub stage: Stage,
    /// At shutdown, what follows: it picks the line drawn (FRN-SRS-107).
    pub action: Option<ShutdownAction>,
    /// Backends to try.
    pub choice: Choice,
    /// Size of the memory backend.
    pub memory_size: Size,
    /// The theme to draw.
    pub theme: CompiledTheme,
    /// The palette §11.6 selected.
    pub selection: Selection,
    /// Files.
    pub paths: Paths,
    /// Behave as if SIGTERM arrived after this long (tests and demos).
    pub exit_after: Option<Duration>,
    /// The password agent; `None` under `--no-agent`.
    pub agent: Option<AgentPaths>,
    /// Accessible mode: lines of text here instead of graphics (FRN-SRS-070).
    pub text: Option<TextTarget>,
    /// Reduced motion: the bar jumps to its target and frame sequences show
    /// their first frame (FRN-SRS-052).
    pub reduced_motion: bool,
    /// The journal overlay; `None` in accessible mode, where the console
    /// already shows the log, and in tests.
    pub overlay: Option<OverlayPaths>,
    /// The greeter's console, readied with the theme's canvas at the greetd
    /// handoff (FRN-SRS-106); `None` leaves it alone.
    pub handoff_console: Option<PathBuf>,
    /// The console the kernel brings back at switch-root, readied with the
    /// theme's canvas and the last frame (FRN-SRS-110); `None` leaves it alone.
    pub switch_root: Option<HoldPaths>,
}

/// Why the loop ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reason {
    /// SIGTERM in stage 2 after greetd's start left the handoff marker: greetd
    /// is taking the screen (FRN-SRS-017, FRN-SRS-032).
    Handoff,
    /// SIGTERM in stage 2 without the handoff marker and with no shutdown in
    /// view, such as a password prompt taking the console: no 100 % frame and
    /// no measurement.
    Stopped,
    /// SIGTERM in the initrd: systemd is switching root.
    SwitchRoot,
    /// SIGTERM while the system was stopping.
    Shutdown,
    /// A unit failed (FRN-SRS-034).
    FailedUnit,
    /// Rescue or emergency mode started (FRN-SRS-034).
    Maintenance,
    /// The boot finished with no greetd handoff (booted to a target without
    /// greetd): the splash leaves rather than hold the screen for ever
    /// (FRN-SRS-037).
    BootFinished,
    /// No backend could draw (FRN-SRS-003).
    NoBackend,
    /// Presenting failed for a reason other than a lost output.
    RenderFailed,
    /// `--exit-after` elapsed.
    ExitAfter,
    /// The password agent could not start or lost its question directory:
    /// the splash leaves the questions, and the console, to systemd's
    /// console agent (FRN-SRS-027).
    AgentFailed,
}

impl Reason {
    /// Stable kebab-case name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Handoff => "handoff",
            Self::Stopped => "stopped",
            Self::SwitchRoot => "switch-root",
            Self::Shutdown => "shutdown",
            Self::FailedUnit => "failed-unit",
            Self::Maintenance => "maintenance",
            Self::BootFinished => "boot-finished",
            Self::NoBackend => "no-backend",
            Self::RenderFailed => "render-failed",
            Self::ExitAfter => "exit-after",
            Self::AgentFailed => "agent-failed",
        }
    }
}

/// How the run went.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Outcome {
    /// Why the loop ended.
    pub reason: Reason,
    /// The backend that drew, if any.
    pub backend: Option<&'static str>,
    /// Frames presented.
    pub frames: u64,
    /// Frames the cadence skipped.
    pub dropped: u64,
    /// Process start to first frame.
    pub first_frame_ms: Option<f64>,
    /// The bar's last value.
    pub bar: f32,
    /// Whether D-Bus delivered at least one reading.
    pub dbus: bool,
    /// The bar value the initrd handed over, if any (FRN-SRS-014).
    pub carried_bar: Option<f32>,
    /// The bar value of the first frame presented.
    pub first_bar: Option<f32>,
    /// The last status line drawn (FRN-SRS-050).
    pub last_status: Option<String>,
    /// From the tick that first saw SIGTERM to the output released
    /// (FRN-SRS-033); `None` when the run did not end on SIGTERM. The signal
    /// can arrive up to one frame period before a tick sees it.
    pub release_ms: Option<f64>,
    /// Whether the password agent was up.
    pub agent: bool,
    /// Questions answered.
    pub answered: u32,
    /// The longest a lost output took to present again, from the first frame
    /// that found it lost (FRN-SRS-006); `None` when it was never lost.
    pub reacquire_ms: Option<f64>,
    /// The longest a password question waited, from its file's last write to
    /// the agent opening it (FRN-SRS-020).
    pub ask_detect_ms: Option<f64>,
    /// The longest agent frame that sent an answer or a cancel, the keyboards
    /// released at its end: an upper bound on reply to release (FRN-SRS-028).
    pub grab_release_ms: Option<f64>,
    /// The longest a new journal entry took to reach the shown overlay
    /// (FRN-SRS-062).
    pub overlay_entry_ms: Option<f64>,
}

/// `ms` kept in `worst` if it is the longest seen.
fn longest(worst: &mut Option<f64>, ms: f64) {
    *worst = Some(worst.map_or(ms, |w| w.max(ms)));
}

/// Microseconds as fractional milliseconds, for the report.
#[expect(
    clippy::cast_precision_loss,
    reason = "microsecond waits are far below 2^52"
)]
fn us_to_ms(us: u64) -> f64 {
    us as f64 / 1000.0
}

/// What the loop needs from the process.
pub struct Environment<'a> {
    /// Boot time.
    pub clock: &'a dyn BootClock,
    /// Set by the SIGTERM/SIGINT handler.
    pub terminate: &'a AtomicBool,
    /// `NOTIFY_SOCKET`.
    pub notifier: &'a Notifier,
    /// The D-Bus thread's messages; `None` in the initrd and under `--bus none`.
    pub systemd: Option<Receiver<Event>>,
    /// Process start, for first-frame latency (FRN-SRS-004).
    pub origin: Instant,
    /// Writes a diagnostic (the caller's context and invocation).
    pub emit: &'a dyn Fn(Diagnostic),
    /// The invocation, for diagnostics.
    pub invocation: &'a str,
}

/// Opens the output and runs until a reason to stop.
///
/// A splash never fails a boot: every path ends in `Ok` with the reason, the
/// console restored and `READY=1` sent, so a `Type=notify` unit always
/// starts (FRN-SRS-003, FRN-SRS-036).
///
/// Implements: FRN-SRS-003, FRN-SRS-014, FRN-SRS-015, FRN-SRS-033, FRN-SRS-034, FRN-SRS-036
pub fn run(plan: &Plan, env: &Environment<'_>) -> Outcome {
    run_with(plan, env, open)
}

/// [`run`] with an injectable chain opener (tests use the memory backend).
pub fn run_with(
    plan: &Plan,
    env: &Environment<'_>,
    open_chain: fn(Choice, Size) -> Result<Opened, NoBackend>,
) -> Outcome {
    let started = env.clock.now();
    // An initrd that "ended" after this process started is a stale or
    // damaged file, not a handoff.
    let carried = match plan.stage {
        Stage::System => read_handoff(&plan.paths.runtime.join(HANDOFF_FILE))
            .filter(|handoff| handoff.initrd_end <= started),
        Stage::Initrd | Stage::Shutdown => None,
    };
    // Stage 2 counts from its own start, not from the handoff's initrd end: an
    // initrd splash stopped by a passphrase prompt left long before switch-root,
    // and the typing time is no part of stage 2.
    let timeline = Timeline {
        started,
        stage_origin: match plan.stage {
            Stage::Initrd => Duration::ZERO,
            Stage::System | Stage::Shutdown => started,
        },
        carried,
    };
    let mut outcome = Outcome {
        reason: Reason::NoBackend,
        backend: None,
        frames: 0,
        dropped: 0,
        first_frame_ms: None,
        bar: carried.map_or(0.0, |h| h.bar),
        dbus: false,
        carried_bar: carried.map(|h| h.bar),
        first_bar: None,
        last_status: None,
        release_ms: None,
        agent: false,
        answered: 0,
        reacquire_ms: None,
        ask_detect_ms: None,
        grab_release_ms: None,
        overlay_entry_ms: None,
    };
    let mut output = match start(plan, env, open_chain) {
        Ok(output) => output,
        Err(reason) => {
            outcome.reason = reason;
            notify(env, Notifier::ready, "READY=1");
            return outcome;
        }
    };
    outcome.backend = Some(output.kind());

    let mut session = Session::new(outcome.bar);
    if let Some(paths) = &plan.agent {
        match Agent::open(&paths.ask_dir, &paths.input_sysfs, &paths.input_dev) {
            Ok(agent) => {
                session.agent = Some(agent);
                outcome.agent = true;
                raise_flag(plan, env);
            }
            Err(error) => {
                (env.emit)(
                    Diagnostic::new(
                        Severity::Warn,
                        "AGENT_FAILED",
                        format!(
                            "the password agent cannot start ({error}); leaving questions to the console"
                        ),
                        env.invocation,
                    )
                    .with_priority(Priority::Notice),
                );
                outcome.reason = Reason::AgentFailed;
                return finish(plan, env, output, &mut session, &timeline, outcome);
            }
        }
    }
    if let (Some(paths), Output::Pixels(_)) = (&plan.overlay, &output) {
        session.keys = Some(Navigation::new(&paths.input_sysfs, &paths.input_dev));
        session.overlay = Some(Overlay::new(paths.journalctl.clone()));
    }
    outcome.reason = loop {
        if let Some(reason) = session.tick(plan, env, &mut output, &timeline, &mut outcome) {
            break reason;
        }
        output.pace();
    };
    finish(plan, env, output, &mut session, &timeline, outcome)
}

/// Where the splash draws: pixels through the presenter, or lines of text on
/// the console in accessible mode.
#[expect(
    clippy::large_enum_variant,
    reason = "one per run, owned by the loop; the pixel case is the usual one"
)]
enum Output {
    /// DRM/KMS, fbdev or memory.
    Pixels(Presenter),
    /// The text backend (FRN-SRS-070).
    Text(TextOutput),
}

/// The text backend and the loop's own pacing, which the presenter keeps for
/// the pixel backends.
struct TextOutput {
    console: TextConsole<Sink>,
    cadence: Cadence,
    origin: Instant,
    first: Option<Duration>,
    frames: u64,
}

impl Output {
    /// The backend's name for the report.
    fn kind(&self) -> &'static str {
        match self {
            Self::Pixels(presenter) => presenter.backend().as_str(),
            Self::Text(_) => "text",
        }
    }

    /// Process start to the first frame or line.
    fn first_frame(&self) -> Option<Duration> {
        match self {
            Self::Pixels(presenter) => presenter.stats().first_frame(),
            Self::Text(text) => text.first,
        }
    }

    /// Waits for the next frame deadline.
    fn pace(&mut self) {
        match self {
            Self::Pixels(presenter) => {
                presenter.pace();
            }
            Self::Text(text) => {
                text.cadence.wait();
            }
        }
    }

    /// Releases the output; frames presented and dropped.
    fn close(self) -> Result<(u64, u64), String> {
        match self {
            Self::Pixels(presenter) => presenter
                .close()
                .map(|stats| (stats.frames(), stats.dropped()))
                .map_err(|error| error.to_string()),
            Self::Text(text) => Ok((text.frames, text.cadence.dropped())),
        }
    }
}

/// How far the theme's frame sequence has played: since this process
/// started, or not at all under reduced motion, which keeps the first frame
/// (FRN-SRS-052).
///
/// Implements: FRN-SRS-052
pub fn animation_time(reduced_motion: bool, running: Duration) -> Duration {
    if reduced_motion {
        Duration::ZERO
    } else {
        running
    }
}

/// Marks the agent up, so systemd's console agent stands aside.
fn raise_flag(plan: &Plan, env: &Environment<'_>) {
    if let Err(error) = std::fs::write(plan.paths.runtime.join(AGENT_FLAG), b"") {
        (env.emit)(Diagnostic::new(
            Severity::Warn,
            "AGENT_FLAG",
            format!(
                "cannot mark the password agent up ({error}); systemd's console agent may also ask"
            ),
            env.invocation,
        ));
    }
}

/// The fixed points of a run on the boot clock.
#[derive(Debug, Clone, Copy)]
struct Timeline {
    /// When this process first read the clock.
    started: Duration,
    /// Where this stage's elapsed time counts from: zero (boot) in the initrd,
    /// this process's start in stage 2.
    stage_origin: Duration,
    /// The initrd's handoff, read once at start.
    carried: Option<Handoff>,
}

/// Opens the console in accessible mode, or else the first backend that
/// works and builds the presenter on it.
fn start(
    plan: &Plan,
    env: &Environment<'_>,
    open_chain: fn(Choice, Size) -> Result<Opened, NoBackend>,
) -> Result<Output, Reason> {
    if let Some(target) = &plan.text {
        return match Sink::open(target) {
            Ok(sink) => Ok(Output::Text(TextOutput {
                console: TextConsole::new(sink),
                cadence: Cadence::new(SPLASH_HZ),
                origin: env.origin,
                first: None,
                frames: 0,
            })),
            Err(error) => {
                (env.emit)(
                    Diagnostic::new(
                        Severity::Warn,
                        "NO_BACKEND",
                        format!(
                            "accessible mode cannot write to the console ({error}); the console stays as it is"
                        ),
                        env.invocation,
                    )
                    .with_priority(Priority::Notice),
                );
                Err(Reason::NoBackend)
            }
        };
    }
    let opened = open_chain(plan.choice, plan.memory_size).map_err(|failure| {
        (env.emit)(
            Diagnostic::new(
                Severity::Warn,
                "NO_BACKEND",
                format!(
                    "no backend could draw ({}); the console stays as it is",
                    failure.names()
                ),
                env.invocation,
            )
            .with_priority(Priority::Notice),
        );
        Reason::NoBackend
    })?;
    for attempt in &opened.attempts {
        (env.emit)(Diagnostic::new(
            Severity::Warn,
            "BACKEND_FALLBACK",
            format!("{}; trying the next backend", attempt.error),
            env.invocation,
        ));
    }
    let compositor = match plan.stage {
        Stage::Shutdown => Compositor::with_shutdown(plan.selection, &plan.theme),
        Stage::Initrd | Stage::System => Compositor::with_theme(plan.selection, &plan.theme),
    };
    compositor
        .and_then(|compositor| {
            Presenter::new(
                opened.surface,
                compositor,
                PresenterConfig {
                    hz: SPLASH_HZ,
                    origin: env.origin,
                    choice: plan.choice,
                    // One re-open attempt per frame, never a wait inside one:
                    // a lost output must not hold up SIGTERM (FRN-SRS-033).
                    reacquire_budget: Duration::ZERO,
                    ..PresenterConfig::default()
                },
            )
        })
        .map(Output::Pixels)
        .map_err(|error| {
            (env.emit)(Diagnostic::new(
                Severity::Warn,
                "RENDER_FAILED",
                format!("cannot start drawing: {error}"),
                env.invocation,
            ));
            Reason::RenderFailed
        })
}

/// Releases the output, writes what outlives the process and says goodbye.
fn finish(
    plan: &Plan,
    env: &Environment<'_>,
    output: Output,
    session: &mut Session,
    timeline: &Timeline,
    mut outcome: Outcome,
) -> Outcome {
    // The keyboards first: releasing a grab is one ioctl, and a question still
    // open goes back to the console agent with them (FRN-SRS-028).
    if let Some(agent) = session.agent.as_mut() {
        agent.close();
        let _gone = std::fs::remove_file(plan.paths.runtime.join(AGENT_FLAG));
    }
    if let Some(keys) = session.keys.as_mut() {
        keys.close();
    }
    outcome.bar = session.bar.shown();
    outcome.dbus = session.latest.is_some();
    // The greeter's console takes the canvas while the splash still holds the
    // display, so the kernel brings it back already painted (FRN-SRS-106).
    if outcome.reason == Reason::Handoff
        && matches!(output, Output::Pixels(_))
        && let Some(console) = &plan.handoff_console
    {
        ready_greeter_console(plan, env, console);
    }
    // At switch-root the console the kernel brings back takes the canvas and
    // the last frame, so the logo stays up until stage 2 draws (FRN-SRS-110).
    if let Some(paths) = &plan.switch_root
        && let Output::Pixels(presenter) = &output
        && holds_at_switch_root(outcome.reason, presenter.backend(), || {
            is_mount_point(&paths.sysroot)
        })
    {
        hold_console(plan, env, paths, presenter.frame());
    }
    // Release the output first: greetd is waiting for it (FRN-SRS-033).
    let closed = output.close();
    // Then the overlay's journalctl, whose reaping has no bound of its own.
    if let Some(overlay) = session.overlay.as_mut() {
        overlay.close();
        outcome.overlay_entry_ms = overlay.worst_entry_us().map(us_to_ms);
    }
    outcome.release_ms = session
        .terminate_seen
        .map(|seen| seen.elapsed().as_secs_f64() * 1000.0);
    match closed {
        Ok((frames, dropped)) => {
            outcome.frames = frames;
            outcome.dropped = dropped;
        }
        Err(error) => (env.emit)(Diagnostic::new(
            Severity::Warn,
            "RELEASE_FAILED",
            format!("releasing the output: {error}"),
            env.invocation,
        )),
    }
    persist(
        plan,
        env,
        &outcome,
        timeline,
        session.durations,
        env.clock.now(),
    );
    // A run that never presented a frame still tells systemd it started, or a
    // `Type=notify` unit that exits 0 would be failed with result 'protocol'.
    if !session.ready_sent {
        notify(env, Notifier::ready, "READY=1");
    }
    notify(env, Notifier::stopping, "STOPPING=1");
    outcome
}

/// Paints the greeter's console with the theme's canvas and text colours. A
/// console that cannot be readied costs a warning, never the handoff.
///
/// Implements: FRN-SRS-106
fn ready_greeter_console(plan: &Plan, env: &Environment<'_>, console: &std::path::Path) {
    let palette = Palette::from_selection(plan.selection);
    if let Err(error) = crate::splash::greeter::prepare(
        console,
        palette.color(Role::Background),
        palette.color(Role::Foreground),
    ) {
        (env.emit)(Diagnostic::new(
            Severity::Warn,
            "HANDOFF_CONSOLE",
            format!(
                "cannot ready {} for the greeter: {error}",
                console.display()
            ),
            env.invocation,
        ));
    }
}

/// Whether the initrd splash leaves its frame on the console as it stops: only
/// at switch-root, only from DRM, whose driver puts its console back on the
/// screen, and only once the real root is mounted, so a splash stopped for
/// emergency mode leaves the shell a plain console. `sysroot_mounted` is asked
/// last, and only then.
///
/// Implements: FRN-SRS-110
fn holds_at_switch_root(
    reason: Reason,
    backend: BackendKind,
    sysroot_mounted: impl FnOnce() -> bool,
) -> bool {
    reason == Reason::SwitchRoot && backend == BackendKind::Drm && sysroot_mounted()
}

/// Readies the console the kernel brings back at switch-root; each step that
/// fails is a `SWITCH_ROOT_CONSOLE` warning, never a failed stop. A frame left
/// on the console is marked with [`HELD_MARKER`].
///
/// Implements: FRN-SRS-110, FRN-SRS-112
fn hold_console(plan: &Plan, env: &Environment<'_>, paths: &HoldPaths, frame: &Frame) {
    let palette = Palette::from_selection(plan.selection);
    let Held { console, frame } = crate::splash::switch_root::hold(
        paths,
        frame,
        palette.color(Role::Background),
        palette.color(Role::Foreground),
    );
    let failures = [
        console.map(|error| format!("cannot ready {}: {error}", paths.console.display())),
        match frame {
            Some(error) => Some(format!("cannot leave the frame on the console: {error}")),
            // The frame is on the console: an emergency shell started from here
            // finds the mark and gets its console reset first (FRN-SRS-112).
            None => std::fs::create_dir_all(&plan.paths.runtime)
                .and_then(|()| std::fs::write(plan.paths.runtime.join(HELD_MARKER), b""))
                .err()
                .map(|error| format!("cannot mark the frame as left on the console: {error}")),
        },
    ];
    for message in failures.into_iter().flatten() {
        (env.emit)(Diagnostic::new(
            Severity::Warn,
            "SWITCH_ROOT_CONSOLE",
            message,
            env.invocation,
        ));
    }
}

/// Frames dropped in a row because the display had not completed its last
/// flip, timed on the boot clock from the first of them.
#[derive(Debug, Default)]
struct Stall {
    since: Option<Duration>,
}

impl Stall {
    /// A frame was presented, so the last flip landed: any stall is over.
    fn clear(&mut self) {
        self.since = None;
    }

    /// A frame was dropped at `now`. `true` once frames have been dropped for
    /// longer than [`FLIP_STALL_LIMIT`].
    fn late(&mut self, now: Duration) -> bool {
        let since = *self.since.get_or_insert(now);
        now.saturating_sub(since) > FLIP_STALL_LIMIT
    }
}

/// Mutable loop state.
struct Session {
    bar: Bar,
    durations: Option<Durations>,
    next_cache_look: Duration,
    latest: Option<Snapshot>,
    connected: bool,
    dbus_notice_sent: bool,
    lost_output_reported: bool,
    /// When the output was last found lost, while it still is.
    lost_since: Option<Duration>,
    late_flip_reported: bool,
    stall: Stall,
    ready_sent: bool,
    /// When the loop first saw the terminate flag.
    terminate_seen: Option<Instant>,
    /// Failed units at the first reading. Units that failed before the splash
    /// could see them (the initrd's, or any before the bus came up) are not a
    /// unit entering the failed state now (FRN-SRS-034).
    failed_baseline: Option<u32>,
    /// The unit of the last job systemd's signals reported failed.
    failed_job: Option<String>,
    /// The last `NFailedUnits` systemd's signals reported, and since when.
    failed_count: Option<(u32, Duration)>,
    /// The password agent, while it is up.
    agent: Option<Agent<Keyboards>>,
    /// The overlay's keys, read without a grab.
    keys: Option<Navigation>,
    /// The journal overlay.
    overlay: Option<Overlay>,
}

impl Session {
    fn new(bar: f32) -> Self {
        Self {
            bar: Bar::new(bar),
            durations: None,
            next_cache_look: Duration::ZERO,
            latest: None,
            connected: false,
            dbus_notice_sent: false,
            lost_output_reported: false,
            lost_since: None,
            late_flip_reported: false,
            stall: Stall::default(),
            ready_sent: false,
            terminate_seen: None,
            failed_baseline: None,
            failed_job: None,
            failed_count: None,
            agent: None,
            keys: None,
            overlay: None,
        }
    }

    /// One frame: read every input, draw, and decide whether to stop.
    fn tick(
        &mut self,
        plan: &Plan,
        env: &Environment<'_>,
        output: &mut Output,
        timeline: &Timeline,
        outcome: &mut Outcome,
    ) -> Option<Reason> {
        let now = env.clock.now();
        let running = now.saturating_sub(timeline.started);
        self.look_for_cache(plan, now);
        if let Some(reason) = self.drain(env, now) {
            return Some(reason);
        }
        if plan.stage == Stage::System {
            self.check_dbus_deadline(env, running);
        }
        let exit_after = plan.exit_after.is_some_and(|after| running >= after);
        let terminating = env.terminate.load(Ordering::SeqCst) || exit_after;
        if terminating && self.terminate_seen.is_none() {
            self.terminate_seen = Some(Instant::now());
        }
        let stopping = self.latest.as_ref().is_some_and(Snapshot::is_stopping);
        // Only greetd's start leaves the marker; `--exit-after` stands in for it.
        let handed_over = plan.stage == Stage::System
            && terminating
            && !stopping
            && (exit_after || plan.paths.runtime.join(HANDOFF_MARKER).exists());
        // Implements: FRN-SRS-111
        //
        // The module's stop once the boot is done without greetd: the one end
        // a stage-2 splash with no D-Bus connection has besides shutdown.
        let finished = plan.stage == Stage::System
            && terminating
            && !stopping
            && !handed_over
            && plan.paths.runtime.join(FINISHED_MARKER).exists();
        let inputs = Inputs {
            elapsed: now.saturating_sub(timeline.stage_origin),
            cached: self.durations.and_then(|d| match plan.stage {
                Stage::Initrd => d.initrd,
                Stage::System => d.stage2,
                Stage::Shutdown => None,
            }),
            systemd_progress: self
                .latest
                .as_ref()
                .filter(|_| self.connected)
                .map(|s| s.progress),
            handoff: handed_over,
        };
        let shown = self.bar.advance(
            target(plan.stage, &inputs),
            now,
            terminating || plan.reduced_motion,
        );
        let prompt = match self.ask(env, outcome) {
            Ok(prompt) => prompt,
            Err(reason) => return Some(reason),
        };
        let overlay = self.navigate(now, prompt.is_some());
        let scene = match plan.stage {
            // The shutdown layout: the logo and its one line (FRN-SRS-035).
            Stage::Shutdown => Scene::new(0)
                .without_progress()
                .with_status(plan.theme.meta().shutdown.line(plan.action)),
            Stage::Initrd | Stage::System => Scene::from_fraction(shown).with_status(
                self.latest
                    .as_ref()
                    .and_then(|s| s.job.clone())
                    .unwrap_or_default(),
            ),
        }
        .with_time(animation_time(plan.reduced_motion, running))
        .with_overlay(overlay)
        .with_prompt(prompt);
        if let Err(reason) = self.present(env, output, &scene, outcome, now) {
            return Some(reason);
        }
        // Ready after the first attempt: after the first frame, or at once when
        // the output is lost mid-swap, since a splash that waits for the native
        // driver is still running and must not be killed for a late READY=1
        // (FRN-SRS-036).
        if !self.ready_sent {
            notify(env, Notifier::ready, "READY=1");
            self.ready_sent = true;
        }
        if outcome.first_frame_ms.is_none()
            && let Some(first) = output.first_frame()
        {
            outcome.first_frame_ms = Some(first.as_secs_f64() * 1000.0);
            (env.emit)(Diagnostic::new(
                Severity::Info,
                "FIRST_FRAME",
                format!(
                    "first frame presented {:.1} ms after process start",
                    first.as_secs_f64() * 1000.0
                ),
                env.invocation,
            ));
        }
        terminating.then_some(
            match (exit_after, plan.stage, stopping, handed_over, finished) {
                (true, ..) => Reason::ExitAfter,
                (false, Stage::Initrd, ..) => Reason::SwitchRoot,
                (false, Stage::Shutdown, ..) | (false, Stage::System, true, ..) => Reason::Shutdown,
                (false, Stage::System, false, true, _) => Reason::Handoff,
                (false, Stage::System, false, false, true) => Reason::BootFinished,
                (false, Stage::System, false, false, false) => Reason::Stopped,
            },
        )
    }

    /// One agent tick: the open question as the frame draws it. An agent that
    /// can no longer read its directory ends the run, so the console agent
    /// takes the questions (FRN-SRS-027).
    fn ask(
        &mut self,
        env: &Environment<'_>,
        outcome: &mut Outcome,
    ) -> Result<Option<PromptView>, Reason> {
        let Some(agent) = self.agent.as_mut() else {
            return Ok(None);
        };
        let now_us = monotonic_us();
        let ticked = Instant::now();
        let activity = match agent.tick(now_us) {
            Ok(activity) => activity,
            Err(error) => {
                (env.emit)(
                    Diagnostic::new(
                        Severity::Warn,
                        "AGENT_FAILED",
                        format!(
                            "the password agent stopped ({error}); leaving questions to the console"
                        ),
                        env.invocation,
                    )
                    .with_priority(Priority::Notice),
                );
                return Err(Reason::AgentFailed);
            }
        };
        let seen_after = record_waits(outcome, activity, agent.opened_after_us(), ticked.elapsed());
        report(env, activity, seen_after, outcome);
        if agent.stranded(now_us) {
            (env.emit)(
                Diagnostic::new(
                    Severity::Warn,
                    "ASK_STRANDED",
                    "no keyboard for the open password question; leaving it to the console",
                    env.invocation,
                )
                .with_priority(Priority::Notice),
            );
            return Err(Reason::AgentFailed);
        }
        Ok(agent.view().map(|view| PromptView {
            message: view.message.to_owned(),
            field: match view.echo {
                Some(text) => Field::Clear(EchoText::new(text)),
                None => Field::Masked(view.typed),
            },
            notice: view.rejected.then(|| REJECTED_NOTICE.to_owned()),
        }))
    }

    /// What systemd's signals said (P-045): a queued rescue or emergency
    /// target, or more failed units than at the first reading for
    /// [`SIGNAL_SETTLE`]. Signals arrive as the events happen, so the exit
    /// does not wait for the next poll's answers (FRN-SRS-034).
    ///
    /// A failed job alone is not a failed unit: a service that fails its
    /// start and is restarted (`Restart=`) ends its job `failed` and is
    /// counted failed for an instant, and a device job that times out leaves
    /// no unit failed. So only a count that stays above the baseline ends
    /// the splash; the last failed job only names the unit. A failure while
    /// the system is stopping is part of the shutdown, not of the boot.
    ///
    /// Implements: FRN-SRS-034
    fn signalled(
        &self,
        env: &Environment<'_>,
        now: Duration,
        maintenance_queued: bool,
    ) -> Option<Reason> {
        if self.latest.as_ref().is_some_and(Snapshot::is_stopping) {
            return None;
        }
        if maintenance_queued {
            (env.emit)(Diagnostic::new(
                Severity::Warn,
                "MAINTENANCE",
                "rescue or emergency mode was queued; leaving the screen to the console",
                env.invocation,
            ));
            return Some(Reason::Maintenance);
        }
        let (count, since) = self.failed_count?;
        let baseline = self.failed_baseline?;
        if count <= baseline || now.saturating_sub(since) < SIGNAL_SETTLE {
            return None;
        }
        let message = self.failed_job.as_ref().map_or_else(
            || "a unit failed during the boot; leaving the screen to the console".to_owned(),
            |unit| format!("`{unit}` failed during the boot; leaving the screen to the console"),
        );
        (env.emit)(Diagnostic::new(
            Severity::Warn,
            "UNIT_FAILED",
            message,
            env.invocation,
        ));
        Some(Reason::FailedUnit)
    }

    /// The overlay's frame: its keys, read without a grab, and the journal's
    /// new entries; what to draw, if it is shown.
    fn navigate(
        &mut self,
        now: Duration,
        prompt_open: bool,
    ) -> Option<fairing_render::OverlayView> {
        let (keys, overlay) = (self.keys.as_mut()?, self.overlay.as_mut()?);
        keys.scan(now);
        let mut pressed: Vec<Nav> = Vec::new();
        keys.read(|key| pressed.push(key));
        if prompt_open {
            // The agent's grab hides every release from the overlay: a
            // modifier let go during the prompt would read as held after it.
            keys.release_modifiers();
        }
        overlay.frame(&pressed, prompt_open, monotonic_us())
    }

    /// Reports, once, that D-Bus missed its deadline (FRN-SRS-016).
    fn check_dbus_deadline(&mut self, env: &Environment<'_>, running: Duration) {
        if self.connected || self.dbus_notice_sent || running < DBUS_DEADLINE {
            return;
        }
        self.dbus_notice_sent = true;
        (env.emit)(
            Diagnostic::new(
                Severity::Warn,
                "DBUS_DEGRADED",
                format!(
                    "no D-Bus connection within {} s; the bar follows the cached boot duration",
                    DBUS_DEADLINE.as_secs()
                ),
                env.invocation,
            )
            .with_priority(Priority::Notice),
        );
    }

    /// Presents one frame. A lost output is retried next tick with the last
    /// frame left up, and a frame dropped while the last flip is still in
    /// flight is skipped until the display has been stuck for
    /// [`FLIP_STALL_LIMIT`]; any other failure ends the run.
    fn present(
        &mut self,
        env: &Environment<'_>,
        output: &mut Output,
        scene: &Scene,
        outcome: &mut Outcome,
        now: Duration,
    ) -> Result<(), Reason> {
        let presenter = match output {
            Output::Pixels(presenter) => presenter,
            Output::Text(text) => return self.write(env, text, scene, outcome, now),
        };
        match presenter.present(scene) {
            Ok(()) => {
                self.stall.clear();
                if let Some(since) = self.lost_since.take() {
                    let ms = now.saturating_sub(since).as_secs_f64() * 1000.0;
                    longest(&mut outcome.reacquire_ms, ms);
                    (env.emit)(Diagnostic::new(
                        Severity::Ok,
                        "OUTPUT_BACK",
                        format!("the output is back after {ms:.0} ms"),
                        env.invocation,
                    ));
                }
                outcome.first_bar.get_or_insert(self.bar.shown());
                outcome.last_status = scene.status().map(str::to_owned);
                Ok(())
            }
            Err(error) if error.is_lost() => {
                // The output is mid-swap (simpledrm to the native driver).
                if !self.lost_output_reported {
                    self.lost_output_reported = true;
                    (env.emit)(Diagnostic::new(
                        Severity::Warn,
                        "OUTPUT_LOST",
                        format!("{error}; retrying every frame"),
                        env.invocation,
                    ));
                }
                let since = *self.lost_since.get_or_insert(now);
                // A question nobody can see is not answered blind: the
                // console agent takes it once the splash has gone.
                if scene.prompt().is_some() && now.saturating_sub(since) > BLIND_PROMPT_LIMIT {
                    (env.emit)(
                        Diagnostic::new(
                            Severity::Warn,
                            "ASK_BLIND",
                            "a password question is open but the output is lost; leaving it to the console",
                            env.invocation,
                        )
                        .with_priority(Priority::Notice),
                    );
                    return Err(Reason::AgentFailed);
                }
                Ok(())
            }
            Err(error) => {
                if error.kind() == RenderErrorKind::Timeout && !self.stall.late(now) {
                    if !self.late_flip_reported {
                        self.late_flip_reported = true;
                        (env.emit)(Diagnostic::new(
                            Severity::Warn,
                            "FLIP_LATE",
                            format!("{error}; dropping the frame"),
                            env.invocation,
                        ));
                    }
                    return Ok(());
                }
                (env.emit)(Diagnostic::new(
                    Severity::Warn,
                    "RENDER_FAILED",
                    format!("drawing failed: {error}"),
                    env.invocation,
                ));
                Err(Reason::RenderFailed)
            }
        }
    }

    /// Writes one scene as text (FRN-SRS-071). A console that cannot be
    /// written ends the run, and so does one that has not taken an open
    /// question for [`BLIND_PROMPT_LIMIT`] (a tty stopped with Scroll Lock,
    /// which the agent's grab keeps stopped): a question is never asked
    /// where nobody sees it.
    fn write(
        &mut self,
        env: &Environment<'_>,
        text: &mut TextOutput,
        scene: &Scene,
        outcome: &mut Outcome,
        now: Duration,
    ) -> Result<(), Reason> {
        match text.console.present(scene, now) {
            Ok(_lines) => {
                text.frames += 1;
                if text.console.bytes_written() > 0 {
                    text.first.get_or_insert_with(|| text.origin.elapsed());
                }
                outcome.first_bar.get_or_insert(self.bar.shown());
                outcome.last_status = scene.status().map(str::to_owned);
                if scene.prompt().is_none() || text.console.prompt_written() {
                    self.lost_since = None;
                    return Ok(());
                }
                let since = *self.lost_since.get_or_insert(now);
                if now.saturating_sub(since) > BLIND_PROMPT_LIMIT {
                    (env.emit)(
                        Diagnostic::new(
                            Severity::Warn,
                            "ASK_BLIND",
                            "a password question is open but the console takes nothing; leaving it to the console agent",
                            env.invocation,
                        )
                        .with_priority(Priority::Notice),
                    );
                    return Err(Reason::AgentFailed);
                }
                Ok(())
            }
            Err(error) => {
                (env.emit)(Diagnostic::new(
                    Severity::Warn,
                    "RENDER_FAILED",
                    format!("writing to the console failed: {error}"),
                    env.invocation,
                ));
                Err(Reason::RenderFailed)
            }
        }
    }

    /// Reads the duration cache once it exists; looks again every second until then.
    fn look_for_cache(&mut self, plan: &Plan, now: Duration) {
        if self.durations.is_some() || now < self.next_cache_look {
            return;
        }
        self.next_cache_look = now + CACHE_RETRY;
        let dir = match plan.stage {
            Stage::Initrd => &plan.paths.sysroot_state,
            Stage::System => &plan.paths.state,
            Stage::Shutdown => return,
        };
        let path = dir.join(DURATIONS_FILE);
        if path.exists() {
            self.durations = Some(read_durations(&path));
        }
    }

    /// Takes every pending D-Bus message; returns a reason to stop, if any.
    fn drain(&mut self, env: &Environment<'_>, now: Duration) -> Option<Reason> {
        let rx = env.systemd.as_ref()?;
        let mut maintenance_queued = false;
        while let Ok(event) = rx.try_recv() {
            match event {
                Event::Connected => self.connected = true,
                Event::JobFailed(unit) => self.failed_job = Some(unit),
                Event::MaintenanceQueued => maintenance_queued = true,
                Event::FailedUnits(count) => {
                    // Kept from its first arrival while it stays the same.
                    if self.failed_count.is_none_or(|(last, _)| last != count) {
                        self.failed_count = Some((count, now));
                    }
                }
                Event::Snapshot(snapshot) => {
                    self.connected = true;
                    let baseline = self.failed_baseline.unwrap_or(snapshot.failed_units);
                    // A `reset-failed` lowers the count; a failure after it still counts.
                    self.failed_baseline = Some(baseline.min(snapshot.failed_units));
                    self.latest = Some(snapshot);
                }
                Event::Lost(why) => {
                    if self.connected {
                        (env.emit)(Diagnostic::new(
                            Severity::Warn,
                            "DBUS_LOST",
                            format!("lost the D-Bus connection: {why}; reconnecting"),
                            env.invocation,
                        ));
                    }
                    self.connected = false;
                }
            }
        }
        if let Some(reason) = self.signalled(env, now, maintenance_queued) {
            return Some(reason);
        }
        let latest = self.latest.as_ref()?;
        let baseline = self.failed_baseline.unwrap_or(0);
        if latest.failed_units > baseline {
            (env.emit)(Diagnostic::new(
                Severity::Warn,
                "UNIT_FAILED",
                format!(
                    "{} unit(s) failed during the boot; leaving the screen to the console",
                    latest.failed_units - baseline
                ),
                env.invocation,
            ));
            return Some(Reason::FailedUnit);
        }
        if latest.is_maintenance() {
            (env.emit)(Diagnostic::new(
                Severity::Warn,
                "MAINTENANCE",
                "rescue or emergency mode started; leaving the screen to the console",
                env.invocation,
            ));
            return Some(Reason::Maintenance);
        }
        if latest.is_finished() {
            (env.emit)(Diagnostic::new(
                Severity::Info,
                "BOOT_FINISHED",
                "the boot finished without a greeter; leaving the screen to the console",
                env.invocation,
            ));
            return Some(Reason::BootFinished);
        }
        None
    }
}

/// Keeps the agent's two waits in `outcome`: how long an opened question had
/// waited (FRN-SRS-020) and how long the frame that answered or cancelled one
/// took, keyboards released at its end (FRN-SRS-028). Returns the first, in
/// ms, for the journal line.
fn record_waits(
    outcome: &mut Outcome,
    activity: Activity,
    opened_after_us: Option<u64>,
    tick: Duration,
) -> Option<f64> {
    match activity {
        Activity::Opened(_) => {
            let ms = opened_after_us.map(us_to_ms)?;
            longest(&mut outcome.ask_detect_ms, ms);
            Some(ms)
        }
        Activity::Answered | Activity::Cancelled => {
            longest(&mut outcome.grab_release_ms, tick.as_secs_f64() * 1000.0);
            None
        }
        _ => None,
    }
}

/// One journal line for what the agent did; never the secret, nor its length.
///
/// Each is an `[OK]` side effect or a `[WARN]`, never `[INFO]`, which the
/// default severity floor hides: the journal must say when a question opened,
/// which keyboards were grabbed and how it ended.
///
/// `seen_after` is how long an opened question had waited, in ms.
fn report(
    env: &Environment<'_>,
    activity: Activity,
    seen_after: Option<f64>,
    outcome: &mut Outcome,
) {
    let (severity, code, message) = match activity {
        Activity::Idle => return,
        Activity::Opened(0) => (
            Severity::Warn,
            "ASK_NO_KEYBOARD",
            "a password question is open, but no keyboard was found (keyboards are read \
             through evdev, which must be loaded); looking again every second"
                .to_owned(),
        ),
        Activity::Opened(n) => (
            Severity::Ok,
            "ASK_OPENED",
            format!(
                "a password question is open; {n} keyboard(s) grabbed{}",
                seen_after.map_or_else(String::new, |ms| format!(
                    "; seen {ms:.1} ms after it was written"
                ))
            ),
        ),
        Activity::Keyboards(0) => (
            Severity::Warn,
            "ASK_NO_KEYBOARD",
            "the keyboards of the open password question have gone; looking again every second"
                .to_owned(),
        ),
        Activity::Keyboards(n) => (
            Severity::Ok,
            "ASK_KEYBOARDS",
            format!("{n} keyboard(s) grabbed for the open password question"),
        ),
        Activity::KeyboardRefused(kind) => (
            Severity::Warn,
            "ASK_KEYBOARD_REFUSED",
            format!(
                "a keyboard was found but could not be grabbed ({kind}); looking again every second"
            ),
        ),
        Activity::Answered => {
            outcome.answered = outcome.answered.saturating_add(1);
            (
                Severity::Ok,
                "ASK_ANSWERED",
                "the password question was answered".to_owned(),
            )
        }
        Activity::Cancelled => (
            Severity::Ok,
            "ASK_CANCELLED",
            "the password question was cancelled".to_owned(),
        ),
        Activity::Closed => (
            Severity::Ok,
            "ASK_CLOSED",
            "the password question closed; keyboards released".to_owned(),
        ),
        Activity::ReplyFailed(kind) => (
            Severity::Warn,
            "ASK_REPLY_FAILED",
            format!("the answer could not be sent ({kind}); the question stays with systemd"),
        ),
    };
    (env.emit)(Diagnostic::new(severity, code, message, env.invocation));
}

/// Writes what outlives the process: the handoff at switch-root (FRN-SRS-014),
/// the measured durations at the greetd handoff (FRN-SRS-015).
fn persist(
    plan: &Plan,
    env: &Environment<'_>,
    outcome: &Outcome,
    timeline: &Timeline,
    cached: Option<Durations>,
    now: Duration,
) {
    let written = match (plan.stage, outcome.reason) {
        (Stage::Initrd, Reason::SwitchRoot | Reason::ExitAfter) => {
            let path = plan.paths.runtime.join(HANDOFF_FILE);
            write_handoff(
                &path,
                &Handoff {
                    bar: outcome.bar,
                    initrd_end: now,
                },
            )
            .map(|()| path)
        }
        (Stage::System, Reason::Handoff | Reason::ExitAfter) => {
            let path = plan.paths.state.join(DURATIONS_FILE);
            // An initrd that never ran leaves the previous measurement standing.
            let initrd = timeline
                .carried
                .map(|h| h.initrd_end)
                .or_else(|| cached.and_then(|d| d.initrd));
            write_durations(
                &path,
                &Durations {
                    initrd,
                    stage2: Some(now.saturating_sub(timeline.stage_origin)),
                },
            )
            .map(|()| path)
        }
        _ => return,
    };
    if let Err(error) = written {
        (env.emit)(Diagnostic::new(
            Severity::Warn,
            "STATE_NOT_WRITTEN",
            format!("cannot write the splash state: {error}"),
            env.invocation,
        ));
    }
}

/// Sends a notification; a failure is reported, never fatal.
fn notify(env: &Environment<'_>, send: fn(&Notifier) -> std::io::Result<()>, what: &str) {
    if let Err(error) = send(env.notifier) {
        (env.emit)(Diagnostic::new(
            Severity::Warn,
            "NOTIFY_FAILED",
            format!("cannot send {what} to the service manager: {error}"),
            env.invocation,
        ));
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::os::unix::net::UnixDatagram;
    use std::sync::mpsc;

    use fairing_theme::Theme;

    use super::*;

    /// A boot clock that advances 10 ms every time it is read.
    struct Ticking(Cell<Duration>);

    impl BootClock for Ticking {
        fn now(&self) -> Duration {
            let now = self.0.get() + Duration::from_millis(10);
            self.0.set(now);
            now
        }
    }

    fn memory(_choice: Choice, size: Size) -> Result<Opened, NoBackend> {
        open(Choice::Memory, size)
    }

    fn nothing(_choice: Choice, _size: Size) -> Result<Opened, NoBackend> {
        let attempt = |backend| fairing_render::Attempt {
            backend,
            error: fairing_render::RenderError::new(
                fairing_render::RenderErrorKind::NotFound,
                "no device",
            ),
            elapsed: Duration::ZERO,
        };
        Err(NoBackend {
            attempts: vec![
                attempt(fairing_render::BackendKind::Drm),
                attempt(fairing_render::BackendKind::Fbdev),
            ],
            elapsed: Duration::ZERO,
        })
    }

    struct Harness {
        dir: tempfile::TempDir,
        listener: UnixDatagram,
        notifier: Notifier,
        diagnostics: RefCell<Vec<Diagnostic>>,
    }

    impl Harness {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
            let socket = dir.path().join("notify");
            let listener = UnixDatagram::bind(&socket).unwrap_or_else(|e| panic!("{e}"));
            listener
                .set_nonblocking(true)
                .unwrap_or_else(|e| panic!("{e}"));
            let notifier = Notifier::new(Some(socket.as_os_str()));
            Self {
                dir,
                listener,
                notifier,
                diagnostics: RefCell::new(Vec::new()),
            }
        }

        fn paths(&self) -> Paths {
            Paths {
                runtime: self.dir.path().join("run"),
                state: self.dir.path().join("var"),
                sysroot_state: self.dir.path().join("sysroot"),
            }
        }

        fn plan(&self, stage: Stage, exit_after: Option<Duration>) -> Plan {
            Plan {
                stage,
                action: None,
                choice: Choice::Memory,
                memory_size: Size::new(160, 90).unwrap_or_else(|e| panic!("{e}")),
                theme: CompiledTheme::builtin(),
                selection: Selection::Color(Theme::family_default()),
                paths: self.paths(),
                exit_after,
                agent: None,
                text: None,
                reduced_motion: false,
                overlay: None,
                handoff_console: None,
                switch_root: None,
            }
        }

        /// The agent's directories, under the harness's temporary directory.
        fn agent_paths(&self) -> AgentPaths {
            AgentPaths {
                ask_dir: self.dir.path().join("ask-password"),
                input_sysfs: self.dir.path().join("sys-class-input"),
                input_dev: self.dir.path().join("dev-input"),
            }
        }

        fn run(
            &self,
            plan: &Plan,
            terminate: bool,
            events: Vec<Event>,
            opener: fn(Choice, Size) -> Result<Opened, NoBackend>,
        ) -> Outcome {
            self.run_from(plan, terminate, events, opener, Instant::now())
        }

        /// [`Harness::run`] for a process that started at `origin`.
        fn run_from(
            &self,
            plan: &Plan,
            terminate: bool,
            events: Vec<Event>,
            opener: fn(Choice, Size) -> Result<Opened, NoBackend>,
            origin: Instant,
        ) -> Outcome {
            let flag = AtomicBool::new(terminate);
            let clock = Ticking(Cell::new(Duration::from_secs(5)));
            let (tx, rx) = mpsc::channel();
            for event in events {
                tx.send(event).unwrap_or_else(|e| panic!("{e}"));
            }
            let emit = |d: Diagnostic| self.diagnostics.borrow_mut().push(d);
            let env = Environment {
                clock: &clock,
                terminate: &flag,
                notifier: &self.notifier,
                systemd: (plan.stage == Stage::System).then_some(rx),
                origin,
                emit: &emit,
                invocation: "fairing splash",
            };
            run_with(plan, &env, opener)
        }

        /// Calls `f` with an environment of no D-Bus and no signal.
        fn with_env<R>(&self, origin: Instant, f: impl FnOnce(&Environment<'_>) -> R) -> R {
            let flag = AtomicBool::new(false);
            let clock = Ticking(Cell::new(Duration::from_secs(5)));
            let emit = |d: Diagnostic| self.diagnostics.borrow_mut().push(d);
            let env = Environment {
                clock: &clock,
                terminate: &flag,
                notifier: &self.notifier,
                systemd: None,
                origin,
                emit: &emit,
                invocation: "fairing splash",
            };
            f(&env)
        }

        /// What greetd's start does before it stops the splash.
        fn mark_handoff(&self) {
            let runtime = self.paths().runtime;
            std::fs::create_dir_all(&runtime).unwrap_or_else(|e| panic!("{e}"));
            std::fs::write(runtime.join(HANDOFF_MARKER), b"").unwrap_or_else(|e| panic!("{e}"));
        }

        /// What the module's `fairing-finished.service` does before it
        /// stops the splash.
        fn mark_finished(&self) {
            let runtime = self.paths().runtime;
            std::fs::create_dir_all(&runtime).unwrap_or_else(|e| panic!("{e}"));
            std::fs::write(runtime.join(FINISHED_MARKER), b"").unwrap_or_else(|e| panic!("{e}"));
        }

        fn notifications(&self) -> Vec<String> {
            let mut buf = [0_u8; 64];
            let mut out = Vec::new();
            while let Ok(n) = self.listener.recv(&mut buf) {
                out.push(String::from_utf8_lossy(&buf[..n]).trim().to_owned());
            }
            out
        }

        fn codes(&self) -> Vec<&'static str> {
            self.diagnostics.borrow().iter().map(|d| d.code).collect()
        }
    }

    #[test]
    fn an_agent_that_cannot_start_steps_aside_at_once() {
        // Verifies: FRN-SRS-027
        let harness = Harness::new();
        let mut plan = harness.plan(Stage::Initrd, Some(Duration::from_mins(1)));
        let mut paths = harness.agent_paths();
        // A file where the directory should be: the watch cannot be set.
        paths.ask_dir = harness.dir.path().join("not-a-directory");
        std::fs::write(&paths.ask_dir, b"").unwrap_or_else(|e| panic!("{e}"));
        plan.agent = Some(paths);
        std::fs::create_dir_all(&plan.paths.runtime).unwrap_or_else(|e| panic!("{e}"));
        let started = Instant::now();
        let outcome = harness.run(&plan, false, Vec::new(), memory);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(outcome.reason, Reason::AgentFailed);
        assert!(!outcome.agent);
        assert!(harness.codes().contains(&"AGENT_FAILED"));
        assert_eq!(harness.notifications(), ["READY=1", "STOPPING=1"]);
        assert!(!plan.paths.runtime.join(AGENT_FLAG).exists());
    }

    #[test]
    fn the_agent_runs_in_the_loop_and_lowers_its_flag() {
        let harness = Harness::new();
        let mut plan = harness.plan(Stage::Initrd, Some(Duration::from_millis(100)));
        let paths = harness.agent_paths();
        std::fs::create_dir_all(&paths.ask_dir).unwrap_or_else(|e| panic!("{e}"));
        std::fs::create_dir_all(&paths.input_sysfs).unwrap_or_else(|e| panic!("{e}"));
        // The socket sits in the question directory, as systemd puts it (T-061);
        // nobody listens on it.
        std::fs::write(
            paths.ask_dir.join("ask.1"),
            format!(
                "[Ask]\nSocket={}/sck.1\nMessage=Passphrase\nId=cryptsetup:x\n",
                paths.ask_dir.display()
            ),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        plan.agent = Some(paths);
        std::fs::create_dir_all(&plan.paths.runtime).unwrap_or_else(|e| panic!("{e}"));
        let outcome = harness.run(&plan, false, Vec::new(), memory);
        assert_eq!(outcome.reason, Reason::ExitAfter);
        assert!(outcome.agent);
        // No keyboard in the empty sysfs tree: the question is shown and the
        // journal says why nothing can be typed.
        assert!(
            harness.codes().contains(&"ASK_NO_KEYBOARD"),
            "{:?}",
            harness.codes()
        );
        assert!(
            outcome.ask_detect_ms.is_some_and(|ms| ms < 5000.0),
            "{:?}",
            outcome.ask_detect_ms
        );
        assert!(
            !plan.paths.runtime.join(AGENT_FLAG).exists(),
            "flag lowered"
        );
    }

    #[test]
    fn the_agent_waits_keep_the_longest() {
        let mut outcome = blank();
        let ms = |d: u64| Duration::from_millis(d);
        assert_eq!(
            record_waits(&mut outcome, Activity::Opened(1), Some(4_000), ms(9)),
            Some(4.0)
        );
        assert_eq!(
            record_waits(&mut outcome, Activity::Opened(1), Some(2_500), ms(9)),
            Some(2.5)
        );
        assert_eq!(
            record_waits(&mut outcome, Activity::Opened(1), None, ms(9)),
            None
        );
        assert_eq!(outcome.ask_detect_ms, Some(4.0), "the longest wait");
        assert_eq!(outcome.grab_release_ms, None, "opening releases nothing");
        assert_eq!(
            record_waits(&mut outcome, Activity::Answered, Some(1), ms(3)),
            None
        );
        assert_eq!(
            record_waits(&mut outcome, Activity::Cancelled, None, ms(7)),
            None
        );
        assert_eq!(
            record_waits(&mut outcome, Activity::Answered, None, ms(2)),
            None
        );
        assert_eq!(outcome.grab_release_ms, Some(7.0));
        assert_eq!(
            record_waits(&mut outcome, Activity::Closed, Some(9_000), ms(50)),
            None
        );
        assert_eq!(outcome.ask_detect_ms, Some(4.0));
        assert_eq!(outcome.grab_release_ms, Some(7.0));
    }

    fn snapshot(progress: f64, failed: u32, state: &str, job: Option<&str>) -> Event {
        Event::Snapshot(Snapshot {
            progress,
            failed_units: failed,
            system_state: state.to_owned(),
            job: job.map(str::to_owned),
        })
    }

    #[test]
    fn handoff_draws_one_hundred_percent_and_caches_the_durations() {
        // Verifies: FRN-SRS-015, FRN-SRS-017, FRN-SRS-036
        let harness = Harness::new();
        let plan = harness.plan(Stage::System, None);
        harness.mark_handoff();
        let outcome = harness.run(
            &plan,
            true,
            vec![snapshot(0.4, 0, "starting", None)],
            memory,
        );
        assert_eq!(outcome.reason, Reason::Handoff);
        assert!((outcome.bar - 1.0).abs() < f32::EPSILON, "{}", outcome.bar);
        assert_eq!(outcome.frames, 1);
        assert_eq!(harness.notifications(), ["READY=1", "STOPPING=1"]);
        let cached = read_durations(&plan.paths.state.join(DURATIONS_FILE));
        assert!(cached.stage2.is_some(), "{cached:?}");
        assert_eq!(cached.initrd, None, "no initrd ran, none was cached");
    }

    #[test]
    fn stage_two_starts_from_the_initrd_handoff() {
        // Verifies: FRN-SRS-014
        let harness = Harness::new();
        let plan = harness.plan(Stage::System, Some(Duration::from_millis(150)));
        write_handoff(
            &plan.paths.runtime.join(HANDOFF_FILE),
            &Handoff {
                bar: 0.27,
                initrd_end: Duration::from_secs(4),
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let outcome = harness.run(&plan, false, Vec::new(), memory);
        assert_eq!(outcome.carried_bar, Some(0.27));
        let first = outcome.first_bar.unwrap_or_default();
        // The carried value is rounded up to the file's resolution, never down.
        assert!(
            (0.27..0.2702).contains(&first),
            "first frame showed {first}"
        );
        let cached = read_durations(&plan.paths.state.join(DURATIONS_FILE));
        assert_eq!(cached.initrd, Some(Duration::from_secs(4)));
    }

    #[test]
    fn stage_two_counts_from_its_own_start() {
        // An initrd splash stopped by a passphrase prompt at 1 s; stage 2
        // starts at 5 s. The typing time is no part of stage 2.
        let harness = Harness::new();
        let plan = harness.plan(Stage::System, Some(Duration::from_millis(150)));
        write_handoff(
            &plan.paths.runtime.join(HANDOFF_FILE),
            &Handoff {
                bar: 0.1,
                initrd_end: Duration::from_secs(1),
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let outcome = harness.run(&plan, false, Vec::new(), memory);
        assert_eq!(outcome.carried_bar, Some(0.1));
        let cached = read_durations(&plan.paths.state.join(DURATIONS_FILE));
        let stage2 = cached.stage2.unwrap_or(Duration::MAX);
        assert!(
            stage2 < Duration::from_secs(1),
            "stage 2 measured {stage2:?}"
        );
        assert_eq!(cached.initrd, Some(Duration::from_secs(1)));
    }

    #[test]
    fn the_finished_marker_ends_a_splash_without_d_bus_as_boot_finished() {
        // Verifies: FRN-SRS-111
        let harness = Harness::new();
        let plan = harness.plan(Stage::System, None);
        harness.mark_finished();
        let outcome = harness.run(&plan, true, Vec::new(), memory);
        assert_eq!(outcome.reason, Reason::BootFinished);
        assert!(!outcome.dbus);
        assert!(outcome.bar < 1.0, "{}", outcome.bar);
        // Not a handoff: no duration is cached and no console is touched.
        assert!(!plan.paths.state.join(DURATIONS_FILE).exists());
    }

    #[test]
    fn the_handoff_marker_wins_over_the_finished_marker() {
        // Verifies: FRN-SRS-111
        let harness = Harness::new();
        let plan = harness.plan(Stage::System, None);
        harness.mark_finished();
        harness.mark_handoff();
        let outcome = harness.run(&plan, true, Vec::new(), memory);
        assert_eq!(outcome.reason, Reason::Handoff);
    }

    #[test]
    fn the_finished_marker_does_not_end_a_splash_that_is_not_signalled() {
        // Verifies: FRN-SRS-111
        let harness = Harness::new();
        let plan = harness.plan(Stage::System, Some(Duration::from_millis(50)));
        harness.mark_finished();
        let outcome = harness.run(&plan, false, Vec::new(), memory);
        assert_eq!(outcome.reason, Reason::ExitAfter);
    }

    #[test]
    fn a_sigterm_without_the_handoff_marker_is_a_plain_stop() {
        // Verifies: FRN-SRS-017
        let harness = Harness::new();
        let plan = harness.plan(Stage::System, None);
        let outcome = harness.run(
            &plan,
            true,
            vec![snapshot(0.4, 0, "starting", None)],
            memory,
        );
        assert_eq!(outcome.reason, Reason::Stopped);
        assert!(outcome.bar < 1.0, "{}", outcome.bar);
        assert!(
            !plan.paths.state.join(DURATIONS_FILE).exists(),
            "a stop is not a measurement"
        );
    }

    #[test]
    fn the_handoff_readies_the_greeter_console_with_the_canvas() {
        // Verifies: FRN-SRS-106
        let harness = Harness::new();
        let console = harness.dir.path().join("tty1");
        std::fs::write(&console, b"").unwrap_or_else(|e| panic!("{e}"));
        let mut plan = harness.plan(Stage::System, None);
        plan.handoff_console = Some(console.clone());
        harness.mark_handoff();
        let outcome = harness.run(
            &plan,
            true,
            vec![snapshot(0.4, 0, "starting", None)],
            memory,
        );
        assert_eq!(outcome.reason, Reason::Handoff);
        let palette = Palette::from_selection(plan.selection);
        assert_eq!(
            std::fs::read_to_string(&console).unwrap_or_default(),
            crate::splash::greeter::sequence(
                palette.color(Role::Background),
                palette.color(Role::Foreground)
            )
        );
    }

    #[test]
    fn only_drm_at_switch_root_with_the_root_mounted_holds_the_frame() {
        // Verifies: FRN-SRS-110
        assert!(holds_at_switch_root(
            Reason::SwitchRoot,
            BackendKind::Drm,
            || true
        ));
        assert!(!holds_at_switch_root(
            Reason::SwitchRoot,
            BackendKind::Drm,
            || false
        ));
        assert!(!holds_at_switch_root(
            Reason::SwitchRoot,
            BackendKind::Fbdev,
            || true
        ));
        assert!(!holds_at_switch_root(
            Reason::SwitchRoot,
            BackendKind::Memory,
            || true
        ));
        for reason in [
            Reason::Handoff,
            Reason::Stopped,
            Reason::Shutdown,
            Reason::AgentFailed,
        ] {
            assert!(
                !holds_at_switch_root(reason, BackendKind::Drm, || true),
                "{reason:?}"
            );
        }
        // The mount is looked at only once everything else holds.
        let asked = Cell::new(false);
        let _ = holds_at_switch_root(Reason::Stopped, BackendKind::Drm, || {
            asked.set(true);
            true
        });
        assert!(!asked.get());
    }

    #[test]
    fn a_switch_root_console_that_cannot_be_readied_is_a_warning_per_step() {
        // Verifies: FRN-SRS-110
        let harness = Harness::new();
        let plan = harness.plan(Stage::Initrd, None);
        let paths = HoldPaths {
            console: harness.dir.path().join("missing-tty"),
            fb_sysfs: harness.dir.path().join("missing-sysfs"),
            fb_device: harness.dir.path().join("missing-fb0"),
            sysroot: harness.dir.path().join("sysroot"),
        };
        let frame = Frame::new(
            Size::new(2, 1).unwrap_or_else(|e| panic!("{e}")),
            fairing_render::PixelFormat::Xrgb8888,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        harness.with_env(Instant::now(), |env| {
            hold_console(&plan, env, &paths, &frame);
        });
        assert_eq!(
            harness.codes(),
            ["SWITCH_ROOT_CONSOLE", "SWITCH_ROOT_CONSOLE"]
        );

        // A console that takes the sequence costs nothing; it gets the theme's colours.
        std::fs::write(&paths.console, b"").unwrap_or_else(|e| panic!("{e}"));
        harness.with_env(Instant::now(), |env| {
            hold_console(&plan, env, &paths, &frame);
        });
        assert_eq!(harness.codes().len(), 3, "only the framebuffer failed");
        assert!(
            !plan.paths.runtime.join(HELD_MARKER).exists(),
            "no frame left, no mark"
        );
        let palette = Palette::from_selection(plan.selection);
        assert_eq!(
            std::fs::read_to_string(&paths.console).unwrap_or_default(),
            crate::splash::greeter::sequence(
                palette.color(Role::Background),
                palette.color(Role::Foreground)
            )
        );
    }

    #[test]
    fn a_frame_left_on_the_console_is_marked_for_an_emergency_shell() {
        // Verifies: FRN-SRS-112
        let harness = Harness::new();
        let plan = harness.plan(Stage::Initrd, None);
        let sysfs = harness.dir.path().join("fb0-sysfs");
        std::fs::create_dir_all(&sysfs).unwrap_or_else(|e| panic!("{e}"));
        for (name, value) in [
            ("virtual_size", "2,1"),
            ("bits_per_pixel", "32"),
            ("stride", "8"),
            ("name", "i915drmfb"),
        ] {
            std::fs::write(sysfs.join(name), format!("{value}\n"))
                .unwrap_or_else(|e| panic!("{e}"));
        }
        let paths = HoldPaths {
            console: harness.dir.path().join("tty0"),
            fb_sysfs: sysfs,
            fb_device: harness.dir.path().join("fb0"),
            sysroot: harness.dir.path().join("sysroot"),
        };
        std::fs::write(&paths.console, b"").unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(&paths.fb_device, [0x5A_u8; 8]).unwrap_or_else(|e| panic!("{e}"));
        let frame = Frame::new(
            Size::new(2, 1).unwrap_or_else(|e| panic!("{e}")),
            fairing_render::PixelFormat::Xrgb8888,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        harness.with_env(Instant::now(), |env| {
            hold_console(&plan, env, &paths, &frame);
        });
        assert!(harness.codes().is_empty(), "{:?}", harness.codes());
        assert!(plan.paths.runtime.join(HELD_MARKER).is_file());

        // A runtime directory that cannot be made costs a warning, never the stop.
        let mut blocked = harness.plan(Stage::Initrd, None);
        blocked.paths.runtime = paths.console.join("run");
        harness.with_env(Instant::now(), |env| {
            hold_console(&blocked, env, &paths, &frame);
        });
        assert_eq!(harness.codes(), ["SWITCH_ROOT_CONSOLE"]);
    }

    #[test]
    fn a_memory_run_stopped_at_switch_root_touches_no_console() {
        // Verifies: FRN-SRS-110
        let harness = Harness::new();
        let console = harness.dir.path().join("tty0");
        std::fs::write(&console, b"").unwrap_or_else(|e| panic!("{e}"));
        let mut plan = harness.plan(Stage::Initrd, None);
        plan.switch_root = Some(HoldPaths {
            console: console.clone(),
            fb_sysfs: harness.dir.path().join("sysfs"),
            fb_device: harness.dir.path().join("fb0"),
            sysroot: PathBuf::from("/proc"),
        });
        let outcome = harness.run(&plan, true, Vec::new(), memory);
        assert_eq!(outcome.reason, Reason::SwitchRoot);
        assert_eq!(std::fs::read_to_string(&console).unwrap_or_default(), "");
        assert!(!harness.codes().contains(&"SWITCH_ROOT_CONSOLE"));
    }

    #[test]
    fn only_the_handoff_touches_the_greeter_console() {
        // Verifies: FRN-SRS-106
        let harness = Harness::new();
        let console = harness.dir.path().join("tty1");
        std::fs::write(&console, b"").unwrap_or_else(|e| panic!("{e}"));
        let mut plan = harness.plan(Stage::System, None);
        plan.handoff_console = Some(console.clone());
        let outcome = harness.run(
            &plan,
            true,
            vec![snapshot(0.4, 0, "starting", None)],
            memory,
        );
        assert_eq!(outcome.reason, Reason::Stopped);
        assert_eq!(std::fs::read_to_string(&console).unwrap_or_default(), "");
    }

    #[test]
    fn a_greeter_console_that_cannot_be_readied_is_a_warning() {
        // Verifies: FRN-SRS-106
        let harness = Harness::new();
        let mut plan = harness.plan(Stage::System, None);
        plan.handoff_console = Some(harness.dir.path().join("missing-tty"));
        harness.mark_handoff();
        let outcome = harness.run(
            &plan,
            true,
            vec![snapshot(0.4, 0, "starting", None)],
            memory,
        );
        assert_eq!(outcome.reason, Reason::Handoff, "the handoff still happens");
        assert!(
            harness.codes().contains(&"HANDOFF_CONSOLE"),
            "{:?}",
            harness.codes()
        );
    }

    #[test]
    fn a_run_that_draws_nothing_still_reports_ready() {
        // Verifies: FRN-SRS-036
        let harness = Harness::new();
        let plan = harness.plan(Stage::System, None);
        let outcome = harness.run(
            &plan,
            false,
            vec![
                snapshot(0.4, 0, "starting", None),
                snapshot(0.5, 1, "degraded", None),
            ],
            memory,
        );
        assert_eq!(outcome.reason, Reason::FailedUnit);
        assert_eq!(outcome.frames, 0);
        assert_eq!(harness.notifications(), ["READY=1", "STOPPING=1"]);
    }

    #[test]
    fn a_handoff_from_after_this_start_is_ignored() {
        let harness = Harness::new();
        let plan = harness.plan(Stage::System, Some(Duration::from_millis(50)));
        write_handoff(
            &plan.paths.runtime.join(HANDOFF_FILE),
            &Handoff {
                bar: 0.27,
                initrd_end: Duration::from_hours(100),
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let outcome = harness.run(&plan, false, Vec::new(), memory);
        assert_eq!(outcome.carried_bar, None);
    }

    #[test]
    fn switch_root_writes_the_handoff_for_stage_two() {
        // Verifies: FRN-SRS-014
        let harness = Harness::new();
        let plan = harness.plan(Stage::Initrd, None);
        let outcome = harness.run(&plan, true, Vec::new(), memory);
        assert_eq!(outcome.reason, Reason::SwitchRoot);
        let handoff = read_handoff(&plan.paths.runtime.join(HANDOFF_FILE))
            .unwrap_or_else(|| panic!("no handoff written"));
        assert!(handoff.initrd_end > Duration::from_secs(5));
        assert!((handoff.bar - outcome.bar).abs() < 1e-3);
        assert!(outcome.bar <= 0.30, "the initrd owns 30 % at most");
    }

    #[test]
    fn a_failed_unit_or_maintenance_mode_ends_the_splash() {
        // Verifies: FRN-SRS-034
        let harness = Harness::new();
        let plan = harness.plan(Stage::System, Some(Duration::from_mins(1)));
        let failed = harness.run(
            &plan,
            false,
            vec![
                snapshot(0.4, 0, "starting", None),
                snapshot(0.5, 1, "degraded", None),
            ],
            memory,
        );
        assert_eq!(failed.reason, Reason::FailedUnit);
        let rescue = harness.run(
            &plan,
            false,
            vec![snapshot(0.5, 0, "maintenance", None)],
            memory,
        );
        assert_eq!(rescue.reason, Reason::Maintenance);
        assert!(harness.codes().contains(&"UNIT_FAILED"));
        assert!(
            !plan.paths.state.join(DURATIONS_FILE).exists(),
            "a failed boot is not a measurement"
        );
    }

    #[test]
    fn failure_signals_end_the_splash_without_a_poll() {
        // Verifies: FRN-SRS-034
        let harness = Harness::new();
        let plan = harness.plan(Stage::System, Some(Duration::from_mins(1)));
        let failed = harness.run(
            &plan,
            false,
            vec![
                snapshot(0.3, 1, "starting", None),
                Event::JobFailed("nginx.service".to_owned()),
                Event::FailedUnits(2),
            ],
            memory,
        );
        assert_eq!(failed.reason, Reason::FailedUnit);
        assert!(
            harness
                .diagnostics
                .borrow()
                .iter()
                .any(|d| d.code == "UNIT_FAILED" && d.message.contains("`nginx.service`"))
        );
        let rescue = harness.run(&plan, false, vec![Event::MaintenanceQueued], memory);
        assert_eq!(rescue.reason, Reason::Maintenance);
    }

    #[test]
    fn signals_of_no_lasting_failure_change_nothing() {
        // Verifies: FRN-SRS-034
        let harness = Harness::new();
        let plan = harness.plan(Stage::System, Some(Duration::from_millis(400)));
        for events in [
            // A service restarted after a failed start: its job failed, it
            // was counted failed for an instant.
            vec![
                snapshot(0.3, 1, "starting", None),
                Event::JobFailed("flaky.service".to_owned()),
                Event::FailedUnits(2),
                Event::FailedUnits(1),
            ],
            // A device that timed out: a failed job, no failed unit.
            vec![
                snapshot(0.3, 0, "starting", None),
                Event::JobFailed("dev-sdz.device".to_owned()),
            ],
            // No baseline to rise above.
            vec![Event::FailedUnits(4)],
            // A failure during a shutdown is the shutdown's.
            vec![snapshot(0.9, 0, "stopping", None), Event::FailedUnits(3)],
        ] {
            let outcome = harness.run(&plan, false, events, memory);
            assert_eq!(outcome.reason, Reason::ExitAfter);
        }
    }

    #[test]
    fn units_that_failed_before_the_first_reading_do_not_end_the_splash() {
        // Verifies: FRN-SRS-034
        let harness = Harness::new();
        let plan = harness.plan(Stage::System, Some(Duration::from_millis(100)));
        let outcome = harness.run(
            &plan,
            false,
            vec![snapshot(0.3, 2, "starting", None)],
            memory,
        );
        assert_eq!(outcome.reason, Reason::ExitAfter);
    }

    #[test]
    fn reduced_motion_holds_the_first_frame() {
        // Verifies: FRN-SRS-052
        for running in [
            Duration::ZERO,
            Duration::from_millis(40),
            Duration::from_mins(3),
        ] {
            assert_eq!(animation_time(true, running), Duration::ZERO);
            assert_eq!(animation_time(false, running), running);
        }
    }

    #[test]
    fn reduced_motion_moves_the_bar_without_easing() {
        // Verifies: FRN-SRS-052
        let harness = Harness::new();
        let mut plan = harness.plan(Stage::Initrd, Some(Duration::from_millis(100)));
        let eased = harness.run(&plan, false, Vec::new(), memory);
        plan.reduced_motion = true;
        let jumped = harness.run(&plan, false, Vec::new(), memory);
        // Five seconds into a first boot the target is about 0.19: the
        // eased bar starts from zero, the reduced one is there at once.
        let eased = eased.first_bar.unwrap_or(1.0);
        let jumped = jumped.first_bar.unwrap_or(0.0);
        assert!(eased < 0.01, "{eased}");
        assert!(jumped > 0.15, "{jumped}");
    }

    #[test]
    fn accessible_mode_writes_lines_and_steps_aside_without_a_console() {
        // Verifies: FRN-SRS-070
        let harness = Harness::new();
        let mut plan = harness.plan(Stage::Initrd, Some(Duration::from_millis(100)));
        let console = harness.dir.path().join("console");
        std::fs::write(&console, b"").unwrap_or_else(|e| panic!("{e}"));
        plan.text = Some(TextTarget::Console(console.clone()));
        let outcome = harness.run(&plan, false, Vec::new(), memory);
        assert_eq!(outcome.backend, Some("text"));
        assert_eq!(outcome.reason, Reason::ExitAfter);
        assert!(outcome.first_frame_ms.is_some());
        let written = std::fs::read_to_string(&console).unwrap_or_default();
        assert!(written.starts_with("Fairing "), "{written:?}");

        plan.text = Some(TextTarget::Console(harness.dir.path().join("missing")));
        let outcome = harness.run(&plan, false, Vec::new(), memory);
        assert_eq!(outcome.reason, Reason::NoBackend);
        assert!(harness.notifications().contains(&"READY=1".to_owned()));
    }

    #[test]
    fn the_shutdown_line_names_what_follows() {
        // Verifies: FRN-SRS-107
        let harness = Harness::new();
        for (action, line) in [
            (Some(ShutdownAction::Reboot), "Restarting"),
            (Some(ShutdownAction::Poweroff), "Powering off"),
            (Some(ShutdownAction::Halt), "Halting"),
            (Some(ShutdownAction::Kexec), "Restarting"),
            (Some(ShutdownAction::SoftReboot), "Restarting"),
            (None, "Shutting down"),
        ] {
            let plan = Plan {
                action,
                ..harness.plan(Stage::Shutdown, Some(Duration::from_millis(50)))
            };
            let outcome = harness.run(&plan, true, Vec::new(), memory);
            assert_eq!(outcome.last_status.as_deref(), Some(line), "{action:?}");
        }
    }

    #[test]
    fn the_shutdown_splash_holds_its_line_until_killed() {
        // Verifies: FRN-SRS-035
        let harness = Harness::new();
        let plan = harness.plan(Stage::Shutdown, Some(Duration::from_millis(300)));
        let held = harness.run(&plan, false, Vec::new(), memory);
        assert_eq!(
            held.reason,
            Reason::ExitAfter,
            "nothing ends it but a signal"
        );
        assert!(held.frames > 1);
        assert_eq!(held.last_status.as_deref(), Some("Shutting down"));
        assert!((held.bar - 0.0).abs() < f32::EPSILON);
        let killed = harness.run(&plan, true, Vec::new(), memory);
        assert_eq!(killed.reason, Reason::Shutdown);
        assert_eq!(killed.frames, 1, "drawn, then gone");
        assert!(!plan.paths.runtime.join(HANDOFF_FILE).exists());
        assert!(!plan.paths.state.join(DURATIONS_FILE).exists());
        assert_eq!(
            harness.notifications(),
            ["READY=1", "STOPPING=1", "READY=1", "STOPPING=1"]
        );
    }

    #[test]
    fn a_question_the_console_never_takes_goes_to_the_console_agent() {
        use std::io::Write as _;
        let harness = Harness::new();
        let mut plan = harness.plan(Stage::Initrd, Some(Duration::from_mins(1)));
        // A console that takes nothing: a FIFO whose buffer is already full,
        // as a tty stopped with Scroll Lock.
        let console = harness.dir.path().join("console");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &console,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let _reader = rustix::fs::open(
            &console,
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let mut filler = crate::splash::console::Sink::open(&TextTarget::Console(console.clone()))
            .unwrap_or_else(|e| panic!("{e}"));
        while filler.write(&[b'x'; 4096]).is_ok() {}
        plan.text = Some(TextTarget::Console(console));
        let paths = harness.agent_paths();
        std::fs::create_dir_all(&paths.ask_dir).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(
            paths.ask_dir.join("ask.1"),
            format!(
                "[Ask]\nSocket={}/sck.1\nMessage=Passphrase\nId=cryptsetup:x\n",
                paths.ask_dir.display()
            ),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        plan.agent = Some(paths);
        std::fs::create_dir_all(&plan.paths.runtime).unwrap_or_else(|e| panic!("{e}"));
        let outcome = harness.run(&plan, false, Vec::new(), memory);
        assert_eq!(outcome.reason, Reason::AgentFailed);
        assert!(
            harness.codes().contains(&"ASK_BLIND"),
            "{:?}",
            harness.codes()
        );
        assert_eq!(outcome.first_frame_ms, None, "nothing reached the console");
    }

    #[test]
    fn a_late_flip_is_a_dropped_frame() {
        let mut stall = Stall::default();
        let first = Duration::from_secs(10);
        assert!(!stall.late(first));
        assert!(!stall.late(first + FLIP_STALL_LIMIT));
        // A frame landed; the next late flip starts a new stall.
        stall.clear();
        assert!(!stall.late(first + FLIP_STALL_LIMIT * 2));
    }

    #[test]
    fn flips_late_for_longer_than_the_limit_end_the_run() {
        let mut stall = Stall::default();
        let first = Duration::from_secs(10);
        assert!(!stall.late(first));
        assert!(stall.late(first + FLIP_STALL_LIMIT + Duration::from_millis(1)));
    }

    #[test]
    fn a_boot_that_finishes_without_greetd_ends_the_splash() {
        let harness = Harness::new();
        let plan = harness.plan(Stage::System, None);
        let outcome = harness.run(
            &plan,
            false,
            vec![
                snapshot(0.9, 0, "starting", None),
                snapshot(1.0, 0, "running", None),
            ],
            memory,
        );
        assert_eq!(outcome.reason, Reason::BootFinished);
        assert!(outcome.bar < 1.0, "{}", outcome.bar);
        assert!(!plan.paths.state.join(DURATIONS_FILE).exists());
    }

    #[test]
    fn sigterm_during_shutdown_is_not_a_handoff() {
        let harness = Harness::new();
        let plan = harness.plan(Stage::System, None);
        let outcome = harness.run(
            &plan,
            true,
            vec![snapshot(1.0, 0, "stopping", None)],
            memory,
        );
        assert_eq!(outcome.reason, Reason::Shutdown);
        assert!(outcome.bar < 1.0);
        assert!(!plan.paths.state.join(DURATIONS_FILE).exists());
    }

    #[test]
    fn no_backend_is_a_notice_and_a_clean_start() {
        // Verifies: FRN-SRS-003
        let harness = Harness::new();
        let plan = harness.plan(Stage::System, None);
        let outcome = harness.run(&plan, false, Vec::new(), nothing);
        assert_eq!(outcome.reason, Reason::NoBackend);
        assert_eq!(outcome.frames, 0);
        assert_eq!(harness.notifications(), ["READY=1"]);
        let diagnostics = harness.diagnostics.borrow();
        let notice = diagnostics
            .iter()
            .find(|d| d.code == "NO_BACKEND")
            .unwrap_or_else(|| panic!("no notice"));
        assert!(
            notice.journal_line().starts_with("<5>"),
            "{}",
            notice.journal_line()
        );
        assert!(
            notice.message.contains("drm") && notice.message.contains("fbdev"),
            "{}",
            notice.message
        );
        assert_eq!(diagnostics.len(), 1, "exactly one journal entry");
    }

    #[test]
    fn missing_dbus_is_reported_once_after_two_seconds() {
        // Verifies: FRN-SRS-016
        let harness = Harness::new();
        // The ticking clock covers 2 s in about 70 frames.
        let plan = harness.plan(Stage::System, Some(Duration::from_millis(2600)));
        let outcome = harness.run(&plan, false, Vec::new(), memory);
        assert_eq!(outcome.reason, Reason::ExitAfter);
        let codes = harness.codes();
        assert_eq!(
            codes.iter().filter(|c| **c == "DBUS_DEGRADED").count(),
            1,
            "{codes:?}"
        );
        assert!(!outcome.dbus);
    }

    #[test]
    fn the_status_line_shows_the_newest_job() {
        // Verifies: FRN-SRS-050
        let harness = Harness::new();
        let plan = harness.plan(Stage::System, Some(Duration::from_millis(100)));
        let outcome = harness.run(
            &plan,
            false,
            vec![snapshot(0.2, 0, "starting", Some("Network Manager"))],
            memory,
        );
        assert_eq!(outcome.last_status.as_deref(), Some("Network Manager"));
        assert!(outcome.dbus);
    }

    /// An outcome before anything happened.
    fn blank() -> Outcome {
        Outcome {
            reason: Reason::NoBackend,
            backend: None,
            frames: 0,
            dropped: 0,
            first_frame_ms: None,
            bar: 0.0,
            dbus: false,
            carried_bar: None,
            first_bar: None,
            last_status: None,
            release_ms: None,
            agent: false,
            answered: 0,
            reacquire_ms: None,
            ask_detect_ms: None,
            grab_release_ms: None,
            overlay_entry_ms: None,
        }
    }

    /// `secs` seconds before now.
    fn ago(secs: u64) -> Instant {
        Instant::now()
            .checked_sub(Duration::from_secs(secs))
            .unwrap_or_else(|| panic!("the clock is younger than {secs} s"))
    }

    #[test]
    fn the_presenter_is_configured_for_the_splash() {
        let harness = Harness::new();
        let plan = harness.plan(Stage::Initrd, None);
        let origin = ago(1);
        let output = harness.with_env(origin, |env| start(&plan, env, memory));
        let Ok(Output::Pixels(presenter)) = output else {
            panic!("no presenter");
        };
        let config = presenter.config();
        assert_eq!(config.hz, SPLASH_HZ);
        assert_eq!(
            config.origin, origin,
            "first frames count from process start"
        );
        assert_eq!(
            config.choice, plan.choice,
            "re-acquired through the same chain"
        );
        assert_eq!(
            config.reacquire_budget,
            Duration::ZERO,
            "never a wait in a frame"
        );
    }

    #[test]
    fn the_first_frame_is_timed_from_process_start_in_milliseconds() {
        let harness = Harness::new();
        let plan = harness.plan(Stage::Initrd, Some(Duration::from_millis(30)));
        let started = Instant::now();
        let outcome = harness.run_from(&plan, false, Vec::new(), memory, ago(10));
        let bound = 10_000.0 + started.elapsed().as_secs_f64() * 1000.0;
        let first = outcome.first_frame_ms.unwrap_or_default();
        assert!((10_000.0..=bound).contains(&first), "{first} ms");
    }

    #[test]
    fn the_release_is_timed_in_milliseconds_and_only_on_a_signal() {
        // Verifies: FRN-SRS-033
        let harness = Harness::new();
        let plan = harness.plan(Stage::Initrd, None);
        let started = Instant::now();
        let outcome = harness.run(&plan, true, Vec::new(), memory);
        let bound = started.elapsed().as_secs_f64() * 1000.0;
        let release = outcome.release_ms.unwrap_or_default();
        // A frame drawn and the output closed take more than a microsecond,
        // and on the memory backend far less than the 100 ms the requirement
        // allows.
        assert!(release > 0.001 && release <= bound, "{release} ms");
        assert!(release < 100.0, "released in {release} ms");
    }

    #[test]
    fn a_failure_signal_must_last_the_settle_time_to_the_tick() {
        // Verifies: FRN-SRS-034
        let harness = Harness::new();
        let plan = harness.plan(Stage::System, Some(Duration::from_mins(1)));
        let outcome = harness.run(
            &plan,
            false,
            vec![snapshot(0.3, 1, "starting", None), Event::FailedUnits(2)],
            memory,
        );
        assert_eq!(outcome.reason, Reason::FailedUnit);
        // The ticking clock moves 10 ms a frame: the count rose at the first
        // tick and has lasted SIGNAL_SETTLE at the twenty-first, which ends
        // the run before it draws.
        assert_eq!(outcome.frames, 20);
        assert_eq!(outcome.release_ms, None, "no signal, no release time");
    }

    #[test]
    fn the_loop_keeps_to_thirty_frames_a_second() {
        let harness = Harness::new();
        let plan = harness.plan(Stage::Initrd, Some(Duration::from_millis(200)));
        let started = Instant::now();
        let outcome = harness.run(&plan, false, Vec::new(), memory);
        assert_eq!(outcome.frames, 20);
        // Twenty frames are eighteen sleeps: the first frame is drawn at
        // once and the first wait only anchors the schedule. Every later
        // deadline is the anchor plus whole periods, so no faster than 31 Hz,
        // the top of the tolerance. A lower bound only, which load cannot
        // break.
        assert_eq!(SPLASH_HZ, 30);
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_secs(18) / 31, "{elapsed:?}");
    }

    #[test]
    fn the_cache_is_looked_for_once_a_second_and_read_once() {
        let harness = Harness::new();
        let plan = harness.plan(Stage::System, None);
        let path = plan.paths.state.join(DURATIONS_FILE);
        let mut session = Session::new(0.0);
        session.look_for_cache(&plan, Duration::ZERO);
        assert_eq!(session.durations, None, "nothing there yet");
        let first = Durations {
            initrd: Some(Duration::from_secs(3)),
            stage2: Some(Duration::from_secs(9)),
        };
        write_durations(&path, &first).unwrap_or_else(|e| panic!("{e}"));
        session.look_for_cache(&plan, Duration::from_millis(500));
        assert_eq!(session.durations, None, "not looked for within the second");
        session.look_for_cache(&plan, CACHE_RETRY);
        assert_eq!(session.durations, Some(first));
        write_durations(&path, &Durations::default()).unwrap_or_else(|e| panic!("{e}"));
        session.look_for_cache(&plan, CACHE_RETRY * 5);
        assert_eq!(session.durations, Some(first), "read once");
    }

    #[test]
    fn missing_dbus_is_reported_at_the_deadline_not_before() {
        // Verifies: FRN-SRS-016
        let harness = Harness::new();
        harness.with_env(Instant::now(), |env| {
            let mut session = Session::new(0.0);
            session
                .check_dbus_deadline(env, DBUS_DEADLINE.saturating_sub(Duration::from_millis(1)));
            assert!(harness.codes().is_empty(), "{:?}", harness.codes());
            session.check_dbus_deadline(env, DBUS_DEADLINE);
            assert_eq!(harness.codes(), ["DBUS_DEGRADED"], "at the deadline itself");
            session.check_dbus_deadline(env, DBUS_DEADLINE * 2);
            assert_eq!(harness.codes(), ["DBUS_DEGRADED"]);
        });
    }

    #[test]
    fn escape_on_a_keyboard_shows_the_overlay_in_the_frame() {
        use std::io::Write as _;
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let sysfs = root.path().join("sys");
        let dev = root.path().join("dev");
        let caps = sysfs.join("event2/device/capabilities");
        std::fs::create_dir_all(&caps).unwrap_or_else(|e| panic!("{e}"));
        std::fs::create_dir_all(&dev).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(caps.join("ev"), "120013\n").unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(caps.join("key"), "fffffffffffffffe\n").unwrap_or_else(|e| panic!("{e}"));
        let node = dev.join("event2");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &node,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let mut session = Session::new(0.0);
        assert_eq!(session.navigate(Duration::ZERO, false), None, "no overlay");
        let mut keys = Navigation::new(&sysfs, &dev);
        keys.scan(Duration::ZERO);
        // Opening a FIFO to write blocks until it has a reader: without the
        // keyboard open the test would hang, not fail.
        assert_eq!(keys.keyboards(), 1, "the keyboard is opened");
        session.keys = Some(keys);
        session.overlay = Some(Overlay::new(PathBuf::from("/nonexistent/journalctl")));
        let mut writer = std::fs::OpenOptions::new()
            .write(true)
            .open(&node)
            .unwrap_or_else(|e| panic!("{e}"));
        // One Escape press, as evdev writes it.
        let mut escape = vec![0_u8; 2 * size_of::<usize>()];
        escape.extend_from_slice(&1_u16.to_ne_bytes());
        escape.extend_from_slice(&1_u16.to_ne_bytes());
        escape.extend_from_slice(&1_i32.to_ne_bytes());
        writer.write_all(&escape).unwrap_or_else(|e| panic!("{e}"));
        let view = session
            .navigate(Duration::from_millis(33), false)
            .unwrap_or_else(|| panic!("the overlay is not shown"));
        assert_eq!(view.scroll, 0);
        assert_eq!(view.lines.len(), 1, "{:?}", view.lines);
        assert!(view.lines[0].contains("cannot be read"), "{:?}", view.lines);
        assert_eq!(
            session.navigate(Duration::from_millis(66), true),
            None,
            "a prompt covers it"
        );
    }

    /// The text backend on `path`.
    fn text_output(path: &std::path::Path) -> TextOutput {
        TextOutput {
            console: TextConsole::new(
                Sink::open(&TextTarget::Console(path.to_path_buf()))
                    .unwrap_or_else(|e| panic!("{e}")),
            ),
            cadence: Cadence::new(SPLASH_HZ),
            origin: Instant::now(),
            first: None,
            frames: 0,
        }
    }

    #[test]
    fn text_lines_without_a_question_never_time_out() {
        let harness = Harness::new();
        let console = harness.dir.path().join("console");
        std::fs::write(&console, b"").unwrap_or_else(|e| panic!("{e}"));
        let mut text = text_output(&console);
        let mut session = Session::new(0.0);
        let mut outcome = blank();
        let scene = Scene::new(10);
        harness.with_env(Instant::now(), |env| {
            for now in [Duration::ZERO, BLIND_PROMPT_LIMIT * 5] {
                let written = session.write(env, &mut text, &scene, &mut outcome, now);
                assert_eq!(written, Ok(()));
            }
        });
        assert_eq!(text.frames, 2);
        assert!(text.first.is_some());
    }

    #[test]
    fn a_question_the_console_does_not_take_is_given_up_after_the_limit() {
        use std::io::Write as _;
        let harness = Harness::new();
        // A console that takes nothing: a FIFO whose buffer is already full.
        let console = harness.dir.path().join("console");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &console,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let _reader = rustix::fs::open(
            &console,
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let mut filler =
            Sink::open(&TextTarget::Console(console.clone())).unwrap_or_else(|e| panic!("{e}"));
        while filler.write(&[b'x'; 4096]).is_ok() {}
        let mut text = text_output(&console);
        let mut session = Session::new(0.0);
        let mut outcome = blank();
        let scene = Scene::new(10).with_prompt(Some(PromptView {
            message: "Passphrase".to_owned(),
            field: Field::Masked(0),
            notice: None,
        }));
        let opened = Duration::from_secs(10);
        harness.with_env(Instant::now(), |env| {
            let mut write = |now| session.write(env, &mut text, &scene, &mut outcome, now);
            assert_eq!(write(opened), Ok(()));
            assert_eq!(write(opened + BLIND_PROMPT_LIMIT), Ok(()), "at the limit");
            assert_eq!(
                write(opened + BLIND_PROMPT_LIMIT + Duration::from_millis(1)),
                Err(Reason::AgentFailed),
                "past it"
            );
        });
    }

    /// A memory presenter whose lost output is never re-acquired, so a
    /// failure injected with `fail_next` reaches `Session::present`.
    fn failing_output(plan: &Plan) -> Output {
        let opened = memory(plan.choice, plan.memory_size).unwrap_or_else(|e| panic!("{e:?}"));
        let compositor =
            Compositor::with_theme(plan.selection, &plan.theme).unwrap_or_else(|e| panic!("{e}"));
        let config = PresenterConfig {
            choice: plan.choice,
            reacquire_budget: Duration::ZERO,
            reopen: nothing,
            ..PresenterConfig::default()
        };
        Output::Pixels(
            Presenter::new(opened.surface, compositor, config).unwrap_or_else(|e| panic!("{e}")),
        )
    }

    /// Makes the next frame of `output` fail with `kind`.
    fn fail_next(output: &mut Output, kind: RenderErrorKind) {
        let Output::Pixels(presenter) = output else {
            panic!("not a presenter");
        };
        presenter
            .memory_mut()
            .unwrap_or_else(|| panic!("not the memory backend"))
            .fail_next(kind);
    }

    fn prompted() -> Scene {
        Scene::new(10).with_prompt(Some(PromptView {
            message: "Passphrase".to_owned(),
            field: Field::Masked(0),
            notice: None,
        }))
    }

    #[test]
    fn a_lost_output_is_reported_once_and_retried_every_frame() {
        let harness = Harness::new();
        let plan = harness.plan(Stage::Initrd, None);
        let mut output = failing_output(&plan);
        let mut session = Session::new(0.0);
        let mut outcome = blank();
        let scene = Scene::new(10);
        let lost = Duration::from_secs(10);
        harness.with_env(Instant::now(), |env| {
            let mut present =
                |output: &mut Output, now| session.present(env, output, &scene, &mut outcome, now);
            for (i, now) in [
                lost,
                lost + Duration::from_millis(33),
                lost + BLIND_PROMPT_LIMIT * 3,
            ]
            .into_iter()
            .enumerate()
            {
                fail_next(&mut output, RenderErrorKind::Lost);
                assert_eq!(present(&mut output, now), Ok(()), "lost frame {i}");
            }
            assert_eq!(present(&mut output, lost + BLIND_PROMPT_LIMIT * 4), Ok(()));
        });
        assert_eq!(
            harness.codes(),
            ["OUTPUT_LOST", "OUTPUT_BACK"],
            "said once, no prompt to strand, and its return said"
        );
        assert_eq!(session.lost_since, None, "a frame landed");
        assert_eq!(
            outcome.reacquire_ms,
            Some((BLIND_PROMPT_LIMIT * 4).as_secs_f64() * 1000.0),
            "timed from the first lost frame"
        );
        assert_eq!(outcome.first_bar, Some(0.0));
    }

    #[test]
    fn a_question_left_undrawn_past_the_limit_goes_to_the_console_agent() {
        let harness = Harness::new();
        let plan = harness.plan(Stage::Initrd, None);
        let mut output = failing_output(&plan);
        let mut session = Session::new(0.0);
        let mut outcome = blank();
        let scene = prompted();
        let lost = Duration::from_secs(10);
        let results = harness.with_env(Instant::now(), |env| {
            let mut lost_frame = |now| {
                fail_next(&mut output, RenderErrorKind::Lost);
                session.present(env, &mut output, &scene, &mut outcome, now)
            };
            [
                lost_frame(lost),
                lost_frame(lost + BLIND_PROMPT_LIMIT),
                lost_frame(lost + BLIND_PROMPT_LIMIT + Duration::from_millis(1)),
            ]
        });
        assert_eq!(results, [Ok(()), Ok(()), Err(Reason::AgentFailed)]);
        assert_eq!(harness.codes(), ["OUTPUT_LOST", "ASK_BLIND"]);
    }

    #[test]
    fn a_frame_drawn_between_losses_restarts_the_prompt_limit() {
        let harness = Harness::new();
        let plan = harness.plan(Stage::Initrd, None);
        let mut output = failing_output(&plan);
        let mut session = Session::new(0.0);
        let mut outcome = blank();
        let scene = prompted();
        let lost = Duration::from_secs(10);
        harness.with_env(Instant::now(), |env| {
            fail_next(&mut output, RenderErrorKind::Lost);
            assert_eq!(
                session.present(env, &mut output, &scene, &mut outcome, lost),
                Ok(())
            );
            let drawn = lost + Duration::from_secs(1);
            assert_eq!(
                session.present(env, &mut output, &scene, &mut outcome, drawn),
                Ok(())
            );
            fail_next(&mut output, RenderErrorKind::Lost);
            let again = lost + BLIND_PROMPT_LIMIT + Duration::from_secs(1);
            assert_eq!(
                session.present(env, &mut output, &scene, &mut outcome, again),
                Ok(())
            );
        });
        assert!(
            !harness.codes().contains(&"ASK_BLIND"),
            "{:?}",
            harness.codes()
        );
    }

    #[test]
    fn late_flips_are_dropped_frames_until_the_stall_limit() {
        let harness = Harness::new();
        let plan = harness.plan(Stage::Initrd, None);
        let mut output = failing_output(&plan);
        let mut session = Session::new(0.0);
        let mut outcome = blank();
        let scene = Scene::new(10);
        let first = Duration::from_secs(10);
        let results = harness.with_env(Instant::now(), |env| {
            let mut late = |now| {
                fail_next(&mut output, RenderErrorKind::Timeout);
                session.present(env, &mut output, &scene, &mut outcome, now)
            };
            [
                late(first),
                late(first + Duration::from_secs(1)),
                late(first + FLIP_STALL_LIMIT),
                late(first + FLIP_STALL_LIMIT + Duration::from_millis(1)),
            ]
        });
        assert_eq!(results, [Ok(()), Ok(()), Ok(()), Err(Reason::RenderFailed)]);
        assert_eq!(harness.codes(), ["FLIP_LATE", "RENDER_FAILED"]);
        assert_eq!(outcome.first_bar, None, "no frame was drawn");
    }

    #[test]
    fn any_other_failure_ends_the_run_at_once() {
        let harness = Harness::new();
        let plan = harness.plan(Stage::Initrd, None);
        let mut output = failing_output(&plan);
        let mut session = Session::new(0.0);
        let mut outcome = blank();
        let scene = Scene::new(10);
        let result = harness.with_env(Instant::now(), |env| {
            fail_next(&mut output, RenderErrorKind::Io);
            session.present(
                env,
                &mut output,
                &scene,
                &mut outcome,
                Duration::from_secs(10),
            )
        });
        assert_eq!(result, Err(Reason::RenderFailed));
        assert_eq!(harness.codes(), ["RENDER_FAILED"]);
    }
}
