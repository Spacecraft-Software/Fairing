// SPDX-FileCopyrightText: 2026 Mohamed Hammad <Mohamed.Hammad@SpacecraftSoftware.org>
// SPDX-License-Identifier: GPL-3.0-or-later
// Rust guideline compliant 2026-05-18

//! Nickel evaluation in a bounded child process (T-050).
//!
//! Nickel's evaluator recurses on the program and has no budget of its own,
//! so a runaway theme (unbounded recursion, a deep import chain) can overflow
//! any stack or exhaust memory, and either aborts the process: the release
//! profile is `panic = "abort"`, and a stack overflow is an abort in any
//! profile. `fairing theme check | compile` and `preview` with a `.ncl`
//! theme therefore evaluate in a child, `fairing theme-worker <theme.ncl>`,
//! a hidden verb that limits its own data segment and CPU time before it
//! evaluates and writes one reply line ([`fairing_theme::nickel::worker_reply`]).
//!
//! The parent waits for the reply under a deadline and kills the child when it
//! passes. A child that dies, of a signal or an exit without a reply, is
//! reported as a theme it could not evaluate, so the command exits 2
//! (`INVALID_ARGUMENT`) instead of aborting. Assets and the compile rules stay
//! in the parent: the child only evaluates.

use std::io::Read as _;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use fairing_theme::nickel::{self, EVALUATION_DEADLINE};
use fairing_theme::{ThemeError, ThemeErrorKind};

use crate::error::AppError;
use crate::output::write_line;

/// The hidden verb the child runs.
pub const VERB: &str = "theme-worker";

/// The child's data segment limit (`RLIMIT_DATA`): heap and every private
/// writable mapping, the 64 MiB evaluation stack included.
///
/// The reference theme evaluates in a few MiB; a runaway evaluation grows by
/// the better part of a gigabyte a second, so it reaches this well inside the
/// deadline and the allocation that crosses it aborts the child alone.
pub const DATA_LIMIT: u64 = 1024 * 1024 * 1024;

/// The child's CPU time limit (`RLIMIT_CPU`), in seconds: a bound that holds
/// even if the parent is gone and cannot kill it.
pub const CPU_LIMIT_SECS: u64 = 10;

/// How long the parent waits for the reply: the child's own evaluation
/// deadline, plus its start and exit.
pub const REPLY_DEADLINE: Duration = EVALUATION_DEADLINE.saturating_add(Duration::from_secs(2));

/// How often the parent looks at the child while it waits.
const POLL: Duration = Duration::from_millis(10);

/// The most of the child's stdout read: the theme as JSON, far below the
/// 4 MiB artefact cap once compiled.
const MAX_REPLY_BYTES: u64 = 16 * 1024 * 1024;

/// The most of the child's stderr kept, for the reason of a crash.
const MAX_STDERR_BYTES: u64 = 64 * 1024;

/// The child: limits itself, evaluates the theme at `path` and writes the
/// reply line on stdout. A refused theme is a reply, not an error: the
/// parent reports it.
///
/// # Errors
///
/// `INTERNAL_ERROR` when a limit cannot be set (the child evaluates nothing
/// unbounded) or stdout cannot be written.
///
/// Implements: FRN-SRS-040, FRN-SRS-041
pub fn run_child(path: &Path, invocation: &str) -> Result<(), AppError> {
    limit_self().map_err(|e| {
        AppError::internal(format!("cannot limit the theme evaluator: {e}"), invocation)
    })?;
    let outcome = nickel::evaluate_json(path);
    write_line(&nickel::worker_reply(&outcome), invocation)
}

fn limit_self() -> std::io::Result<()> {
    use rustix::process::{Resource, Rlimit, setrlimit};
    let bound = |limit: u64| Rlimit {
        current: Some(limit),
        maximum: Some(limit),
    };
    setrlimit(Resource::Data, bound(DATA_LIMIT))?;
    setrlimit(Resource::Cpu, bound(CPU_LIMIT_SECS))?;
    Ok(())
}

/// Evaluates the theme at `path` in a child process of this executable, as
/// JSON text.
///
/// # Errors
///
/// The child's refusal ([`ThemeErrorKind::Contract`] with Nickel's
/// diagnostic, or [`ThemeErrorKind::InvalidSource`]);
/// [`ThemeErrorKind::InvalidSource`] when the child cannot start, passes the
/// deadline, or dies without a reply.
///
/// Implements: FRN-SRS-040, FRN-SRS-041
pub fn evaluate(path: &Path) -> Result<String, ThemeError> {
    let exe = std::env::current_exe()
        .map_err(|e| source_error(format!("cannot find this executable to evaluate in: {e}")))?;
    // No backtrace: the first line the runtime writes names the cause.
    evaluate_with(
        Command::new(exe)
            .arg(VERB)
            .arg(path)
            .env("RUST_BACKTRACE", "0"),
        REPLY_DEADLINE,
    )
}

/// [`evaluate`] with the child's command and the deadline given.
fn evaluate_with(command: &mut Command, deadline: Duration) -> Result<String, ThemeError> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| source_error(format!("cannot start the theme evaluator: {e}")))?;
    let stdout = child.stdout.take().map(|out| drain(out, MAX_REPLY_BYTES));
    let stderr = child.stderr.take().map(|err| drain(err, MAX_STDERR_BYTES));
    let status = wait(&mut child, deadline);
    // The pipes close once the child is gone, so both readers end.
    let reply = stdout.map(join).unwrap_or_default();
    let errors = stderr.map(join).unwrap_or_default();
    match status {
        Waited::Exited(status) if status.success() => {
            let line = String::from_utf8_lossy(&reply);
            nickel::read_worker_reply(line.trim_end())
        }
        Waited::Exited(status) => Err(source_error(died(status, &errors))),
        Waited::Late => Err(source_error(format!(
            "the theme did not finish evaluating within {} s",
            deadline.as_secs()
        ))),
        Waited::Lost(error) => Err(source_error(format!("lost the theme evaluator: {error}"))),
    }
}

enum Waited {
    Exited(ExitStatus),
    Late,
    Lost(std::io::Error),
}

/// Waits for the child until `deadline`, then kills and reaps it.
fn wait(child: &mut Child, deadline: Duration) -> Waited {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Waited::Exited(status),
            Ok(None) if start.elapsed() < deadline => std::thread::sleep(POLL),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Waited::Late;
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Waited::Lost(error);
            }
        }
    }
}

/// Reads at most `limit` bytes of `pipe` on a thread of its own, so neither
/// pipe can fill and stall the child while the parent waits.
fn drain(
    pipe: impl std::io::Read + Send + 'static,
    limit: u64,
) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut pipe = pipe.take(limit);
        // A read error leaves what arrived; the exit status says the rest.
        let _ = pipe.read_to_end(&mut bytes);
        // Past the limit, keep draining so the child is never blocked on a
        // full pipe; the excess is dropped.
        let _ = std::io::copy(&mut pipe.into_inner(), &mut std::io::sink());
        bytes
    })
}

fn join(reader: std::thread::JoinHandle<Vec<u8>>) -> Vec<u8> {
    reader.join().unwrap_or_default()
}

/// Why a child died without a reply, in one sentence for the operator.
fn died(status: ExitStatus, stderr: &[u8]) -> String {
    use std::os::unix::process::ExitStatusExt as _;
    let how = match (status.signal(), status.code()) {
        (Some(signal), _) => format!("was killed by signal {signal}"),
        (None, Some(code)) => format!("exited with status {code}"),
        (None, None) => "stopped".to_owned(),
    };
    let reason = first_line(stderr)
        .map(|line| format!(" ({line})"))
        .unwrap_or_default();
    format!(
        "the theme evaluator {how}{reason}: the theme needs more memory, stack or time \
         than a theme may use ({} MiB of data, {CPU_LIMIT_SECS} s of CPU)",
        DATA_LIMIT / (1024 * 1024)
    )
}

/// The first non-blank line of `text` (the runtime's "has overflowed its
/// stack" or "memory allocation of … failed"), made safe to print: each
/// control character becomes a space.
fn first_line(text: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(text);
    let line = text.lines().find(|l| !l.trim().is_empty())?;
    let printable: String = line
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(200)
        .collect();
    Some(printable.trim().to_owned())
}

fn source_error(message: impl Into<String>) -> ThemeError {
    ThemeError::new(ThemeErrorKind::InvalidSource, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        // From PATH: a build sandbox such as Guix's has no /bin/sh.
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        command
    }

    #[test]
    fn a_reply_is_read_back() {
        let reply = nickel::worker_reply(&Ok("{\"a\":1}".to_owned()));
        let script = format!("printf '%s\\n' '{reply}'");
        let json = evaluate_with(&mut sh(&script), Duration::from_secs(5));
        assert_eq!(json.as_deref(), Ok("{\"a\":1}"));
    }

    #[test]
    fn a_child_killed_by_a_signal_is_a_theme_error_naming_it() {
        let error = evaluate_with(
            &mut sh("echo 'thread overflowed its stack' >&2; echo 'note: more' >&2; kill -ABRT $$"),
            Duration::from_secs(5),
        )
        .err()
        .unwrap_or_else(|| panic!("accepted"));
        assert_eq!(error.kind(), ThemeErrorKind::InvalidSource);
        let message = error.input();
        assert!(message.contains("signal 6"), "{message}");
        assert!(message.contains("overflowed its stack"), "{message}");
    }

    #[test]
    fn a_child_that_exits_without_a_reply_is_a_theme_error() {
        let error = evaluate_with(&mut sh("exit 3"), Duration::from_secs(5))
            .err()
            .unwrap_or_else(|| panic!("accepted"));
        assert_eq!(error.kind(), ThemeErrorKind::InvalidSource);
        assert!(error.input().contains("status 3"), "{}", error.input());
    }

    #[test]
    fn a_child_past_the_deadline_is_killed() {
        let start = Instant::now();
        let error = evaluate_with(&mut sh("exec sleep 30"), Duration::from_millis(200))
            .err()
            .unwrap_or_else(|| panic!("accepted"));
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
        assert!(
            error.input().contains("did not finish"),
            "{}",
            error.input()
        );
    }

    #[test]
    fn a_crash_reason_is_printable() {
        assert_eq!(
            first_line(b"\n t\x1bwo\x07\nthree\n"),
            Some("t wo".to_owned())
        );
        assert_eq!(first_line(b" \n"), None);
    }
}
