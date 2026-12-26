// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Child-process lifecycle for an ACP agent (spec §5 items 1, 6, 7, 9).
//!
//! Two responsibilities live here: observing stderr from the moment the process exists (so an
//! agent that dies during the handshake still produces a diagnosable error), and tearing the whole
//! process tree down in two stages.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::{debug, warn};

use crate::contracts::errors::{AgentError, EngineError};

use super::config::AcpEngineConfig;

/// Enforcement point for agent stderr: the text is counted, never kept.
///
/// stderr comes from an untrusted process and routinely carries credentials, URL user-info,
/// private paths or transcript material. The startup error `reason` and the tracing field built
/// from it reach operators, log storage and persisted task failures, so no byte of that text is
/// rendered or even stored (AGENTS.md "Security and logging"). Counting also bounds memory
/// without a cap: an agent that floods stderr costs nothing.
#[derive(Debug, Default)]
struct StderrTally {
    /// Bytes read so far.
    bytes: u64,
}

impl StderrTally {
    /// Adds `count` more bytes to the total.
    fn add(&mut self, count: usize) {
        self.bytes = self
            .bytes
            .saturating_add(u64::try_from(count).unwrap_or(u64::MAX));
    }

    /// What an error or a log field may say about the stderr: its size, and nothing else.
    ///
    /// Returns `None` when nothing was written, so callers can keep their "no stderr output"
    /// wording instead of reporting an empty capture.
    fn withheld_notice(&self) -> Option<String> {
        (self.bytes > 0).then(|| {
            let unit = if self.bytes == 1 { "byte" } else { "bytes" };
            format!("[withheld: {} {unit}]", self.bytes)
        })
    }
}

/// How long to wait for the exit status once stderr has closed.
///
/// stderr reaching EOF means the child is gone, but `try_wait` only *samples* the status: on a
/// loaded runner the exit can still be a moment away from being observable, and reporting
/// "still running" for a process that has plainly died reads as a contradiction.
const EXIT_STATUS_GRACE: Duration = Duration::from_millis(500);

/// A spawned agent process plus its stderr size tally.
#[derive(Debug)]
pub(super) struct SpawnedAgent {
    child: Child,
    stderr: Arc<Mutex<StderrTally>>,
    stderr_reader: JoinHandle<()>,
}

impl SpawnedAgent {
    /// Spawns the agent with the isolated environment from [`AcpEngineConfig`].
    ///
    /// The caller owns stdin/stdout and hands them to the protocol transport; stderr stays here so
    /// errors can report how much of it there was.
    pub(super) async fn spawn(
        config: &AcpEngineConfig,
        engine_id: &str,
        workdir: &Path,
    ) -> Result<(Self, ChildStdin, ChildStdout), AgentError> {
        let (mut command, profile) = config.build_command(engine_id, workdir)?;
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        let mut child = command
            .spawn()
            .map_err(|error| startup_failed(engine_id, format!("cannot spawn agent: {error}")))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| startup_failed(engine_id, "agent stdin was not captured".to_string()))?;
        let stdout = child.stdout.take().ok_or_else(|| {
            startup_failed(engine_id, "agent stdout was not captured".to_string())
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            startup_failed(engine_id, "agent stderr was not captured".to_string())
        })?;

        debug!(
            engine = engine_id,
            profile = %profile.display(),
            workdir = %workdir.display(),
            "acp agent spawned with a cleared environment"
        );

        let tally = Arc::new(Mutex::new(StderrTally::default()));
        let stderr_reader = spawn_stderr_reader(stderr, tally.clone());

        Ok((
            Self {
                child,
                stderr: tally,
                stderr_reader,
            },
            stdin,
            stdout,
        ))
    }

    /// The size of the stderr written so far, as text that is safe to render.
    ///
    /// Returns `None` when no stderr was read, including when the shared tally cannot be locked:
    /// a failure to read the count must not turn into a claim that stderr was written.
    pub(super) fn stderr_notice(&self) -> Option<String> {
        self.stderr
            .lock()
            .ok()
            .and_then(|tally| tally.withheld_notice())
    }

    /// Exit status if the process already finished.
    pub(super) fn exit_status(&mut self) -> Option<String> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(status.to_string()),
            Ok(None) => None,
            Err(error) => Some(format!("cannot read exit status: {error}")),
        }
    }

    /// Builds the error raised when the agent dies before or during the handshake.
    ///
    /// stderr is drained first: the reader task is the only writer of the tally, and calling this
    /// microseconds after the child died would otherwise report a half-counted size. The exit
    /// status is then awaited for a bounded time rather than sampled once, so a runner that is
    /// slow to make the status observable still reports the real status instead of "still
    /// running".
    ///
    /// The reason carries the exit status and the size of the stderr, and never its text (see
    /// [`StderrTally`]).
    pub(super) async fn early_exit_error(&mut self, engine_id: &str) -> AgentError {
        self.finish().await;
        let status = match self.exit_status() {
            Some(status) => Some(status),
            None => match timeout(EXIT_STATUS_GRACE, self.child.wait()).await {
                Ok(Ok(status)) => Some(status.to_string()),
                _ => None,
            },
        };

        let stderr = self.stderr_notice();
        // An unobserved status is not the same claim as "it exited": the connection can close while
        // the process is still alive, so the wording must not invent an exit.
        let reason = match (status, stderr) {
            (Some(status), Some(stderr)) => format!(
                "agent exited during the handshake ({status}); agent stderr: {stderr} \
                 (agent output can carry credentials)"
            ),
            (Some(status), None) => {
                format!("agent exited during the handshake ({status}) with no stderr output")
            }
            (None, Some(stderr)) => format!(
                "the agent connection closed during the handshake (no exit status observed); \
                 agent stderr: {stderr} (agent output can carry credentials)"
            ),
            (None, None) => {
                "the agent connection closed during the handshake (no exit status observed)"
                    .to_string()
            }
        };
        AgentError::Engine(EngineError::StartupFailed {
            engine: engine_id.to_string(),
            reason,
        })
    }

    /// Stops the agent: stdin EOF, then `SIGTERM`, then `SIGKILL`, all aimed at the process tree.
    ///
    /// Escalation is bounded in time so `close()` cannot hang on an agent that ignores both EOF
    /// and `SIGTERM`: each stage gets `grace`, and the final `SIGKILL` is followed by a bounded
    /// wait for the reaping.
    pub(super) async fn terminate(&mut self, engine_id: &str, grace: Duration) {
        if let Ok(status) = timeout(grace, self.child.wait()).await {
            debug!(engine = engine_id, status = ?status.map(|s| s.to_string()), "agent exited after stdin EOF");
            self.finish().await;
            return;
        }

        warn!(
            engine = engine_id,
            "agent did not exit after stdin EOF; escalating to SIGTERM"
        );
        signal_tree(&mut self.child, SignalKind::Term);

        if let Ok(status) = timeout(grace, self.child.wait()).await {
            debug!(engine = engine_id, status = ?status.map(|s| s.to_string()), "agent exited after SIGTERM");
            self.finish().await;
            return;
        }

        warn!(
            engine = engine_id,
            "agent ignored SIGTERM; escalating to SIGKILL"
        );
        signal_tree(&mut self.child, SignalKind::Kill);
        let _ = timeout(grace, self.child.wait()).await;
        self.finish().await;
    }

    /// Waits for the stderr reader to observe EOF, so the count is complete before an error is
    /// built from it.
    pub(super) async fn finish(&mut self) {
        if !self.stderr_reader.is_finished() {
            let _ = timeout(Duration::from_millis(500), &mut self.stderr_reader).await;
        }
    }
}

/// Signals the whole process tree the child leads.
///
/// The tree, not the child: an agent launched through `npx` is `npx -> node`, and killing only the
/// direct child leaves `node` running and holding the pipes, so the transport never sees EOF and
/// the Session leaks a process it can no longer reach (spec §5.2).
fn signal_tree(child: &mut Child, kind: SignalKind) {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal};
        let Some(pid) = child.id() else {
            return;
        };
        let Some(pid) = Pid::from_raw(pid.cast_signed()) else {
            return;
        };
        let signal = match kind {
            SignalKind::Term => Signal::TERM,
            SignalKind::Kill => Signal::KILL,
        };
        // ESRCH just means the group is already gone.
        let _ = rustix::process::kill_process_group(pid, signal);
    }
    #[cfg(windows)]
    {
        // Windows has no signal a console process can handle the way SIGTERM is handled: an
        // unforced `taskkill` only posts `WM_CLOSE`, which a Node CLI never sees, and the command
        // fails without terminating anything. Attempting it would spend a whole grace period on a
        // stage that cannot succeed, so escalation starts at the forced tree kill. The wait that
        // precedes it (stdin EOF) is unchanged.
        if matches!(kind, SignalKind::Term) {
            return;
        }
        // A Job Object is the documented mechanism, but every API that creates one is `unsafe`,
        // and this crate forbids unsafe code. `taskkill /T /F` is the safe equivalent: it walks
        // the tree by parent id and terminates every member.
        let Some(pid) = child.id() else {
            return;
        };
        let killed = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        // `taskkill` missing or refusing: killing the direct child still beats leaving it, even
        // though the grandchildren are then out of reach.
        if !killed {
            let _ = child.start_kill();
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = kind;
        let _ = child.start_kill();
    }
}

/// Signal to send during teardown.
#[derive(Debug, Clone, Copy)]
enum SignalKind {
    Term,
    Kill,
}

fn startup_failed(engine_id: &str, reason: String) -> AgentError {
    AgentError::Engine(EngineError::StartupFailed {
        engine: engine_id.to_string(),
        reason,
    })
}

/// Drains stderr into the size tally until the stream closes.
///
/// The bytes are read and dropped: they are counted, and nothing keeps them.
fn spawn_stderr_reader(mut stderr: ChildStderr, tally: Arc<Mutex<StderrTally>>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut chunk = [0u8; 1024];
        loop {
            match stderr.read(&mut chunk).await {
                Ok(0) => break,
                Ok(read) => {
                    if let Ok(mut tally) = tally.lock() {
                        tally.add(read);
                    }
                }
                Err(error) => {
                    debug!(error = %error, "agent stderr could not be read");
                    break;
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_tally_reports_only_the_size() {
        let mut tally = StderrTally::default();
        assert_eq!(
            tally.withheld_notice(),
            None,
            "nothing written, nothing to report"
        );
        tally.add(1);
        assert_eq!(
            tally.withheld_notice().as_deref(),
            Some("[withheld: 1 byte]")
        );
        tally.add(1 << 20);
        assert_eq!(
            tally.withheld_notice().as_deref(),
            Some("[withheld: 1048577 bytes]")
        );
        // A flood saturates instead of wrapping back to a small count.
        tally.add(usize::MAX);
        tally.add(usize::MAX);
        assert_eq!(
            tally.withheld_notice().as_deref(),
            Some("[withheld: 18446744073709551615 bytes]")
        );
    }

    #[tokio::test]
    async fn terminate_escalates_to_sigkill_and_reaps() {
        let dir = tempfile::TempDir::new().expect("temporary directory");
        // `sh` that ignores SIGTERM and never reads stdin: EOF and SIGTERM are both ineffective,
        // so only the SIGKILL stage can end it.
        let config = AcpEngineConfig::new("sh", dir.path())
            .args(["-c", "trap '' TERM; while :; do sleep 0.05; done"]);
        let (mut agent, stdin, _stdout) = SpawnedAgent::spawn(&config, "acp:test", dir.path())
            .await
            .expect("spawn succeeds");
        drop(stdin);

        let grace = Duration::from_millis(100);
        let started = std::time::Instant::now();
        agent.terminate("acp:test", grace).await;
        let elapsed = started.elapsed();

        assert!(
            agent.exit_status().is_some(),
            "the child must be reaped after SIGKILL"
        );
        // Three stages of `grace` are expected. The extra second covers what the stages do not
        // bound: on Windows the forced kill runs `taskkill`, and the cost of starting that
        // process is outside this code's control. A teardown that failed to terminate would be
        // an order of magnitude above this bound, not a few milliseconds.
        assert!(
            elapsed < grace * 4 + Duration::from_secs(1),
            "teardown must stay bounded, took {elapsed:?}"
        );
    }

    /// The grandchild is the point: `npx -> node` and `cmd -> ping` both leave a process that
    /// inherited the pipes.
    ///
    /// The assertion does not enumerate processes (which would be racy and platform specific) but
    /// reads stdout to the end: a leaked grandchild still holds the write end, so the read would
    /// block instead of seeing EOF. That is exactly the failure the protocol transport shows when
    /// the tree is not reclaimed. The consequence for a *failing* run is worth knowing: the
    /// grandchild also holds this test binary's stdout, so the report arrives only once that
    /// process is gone — the defect being demonstrated is the hang.
    #[tokio::test]
    async fn terminate_reclaims_grandchildren_that_hold_the_pipes() {
        let dir = tempfile::TempDir::new().expect("temporary directory");
        #[cfg(unix)]
        let config = AcpEngineConfig::new("sh", dir.path()).args(["-c", "sleep 60 & wait"]);
        #[cfg(windows)]
        let config = AcpEngineConfig::new("cmd", dir.path()).args(["/c", "ping -t 127.0.0.1"]);

        let (mut agent, stdin, mut stdout) = SpawnedAgent::spawn(&config, "acp:test", dir.path())
            .await
            .expect("spawn succeeds");
        drop(stdin);

        agent
            .terminate("acp:test", Duration::from_millis(200))
            .await;

        let drained = tokio::time::timeout(Duration::from_secs(10), async {
            let mut sink = Vec::new();
            let _ = stdout.read_to_end(&mut sink).await;
        })
        .await;

        assert!(
            drained.is_ok(),
            "a grandchild is still holding the pipe open: the process tree was not reclaimed"
        );
        assert!(
            agent.exit_status().is_some(),
            "the direct child must be reaped"
        );
    }
}
