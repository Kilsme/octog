// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! `ProcessRunner` over `tokio::process`: every process starts with `env_clear()` and only the
//! requested pairs, is killed when dropped (so a panic in the executor never leaves it running),
//! and is terminated as a whole tree with a bounded wait.

use std::io::IsTerminal;
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

use tokio::process::{Child as TokioChild, Command};

use crate::contracts::{BoxFuture, Child, PortError, ProcessRunner, SpawnRequest};

/// Starts processes through `tokio::process::Command`.
#[derive(Debug, Clone, Copy, Default)]
pub struct TokioProcessRunner;

impl ProcessRunner for TokioProcessRunner {
    fn spawn(&self, request: &SpawnRequest) -> Result<Box<dyn Child>, PortError> {
        let mut command = Command::new(&request.program);
        command
            .args(&request.args)
            .env_clear()
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(terminal_or_null(std::io::stdout().is_terminal()))
            .stderr(terminal_or_null(std::io::stderr().is_terminal()));
        for (name, value) in &request.env {
            command.env(name, value);
        }
        if let Some(dir) = &request.current_dir {
            command.current_dir(dir);
        }
        #[cfg(unix)]
        command.process_group(0);
        let child = command.spawn().map_err(classify_spawn_error)?;
        #[cfg(unix)]
        let group = child.id().unwrap_or(0);
        let pid = child.id().unwrap_or(0);
        Ok(Box::new(ProcessChild {
            inner: child,
            pid,
            #[cfg(unix)]
            group,
        }))
    }
}

/// The child gets the Supervisor's output streams only when they are a terminal. A healthy child
/// outlives the Supervisor and keeps whatever it inherited; inheriting a pipe would keep the
/// pipe open for the caller (a `cargo test`, a CI runner) long after the Supervisor exited.
/// octog's logs are for the operator (RFC 0269 §4a: the Supervisor never parses them).
fn terminal_or_null(is_terminal: bool) -> Stdio {
    if is_terminal {
        Stdio::inherit()
    } else {
        Stdio::null()
    }
}

/// One started process.
pub struct ProcessChild {
    inner: TokioChild,
    /// Process id saved at spawn: tokio forgets it once the child has been waited on, and the
    /// tree must still be terminable after the leader was reaped.
    pid: u32,
    /// Process-group id on Unix: the child leads its own group so the whole tree can be signalled.
    #[cfg(unix)]
    group: u32,
}

impl ProcessChild {
    /// Waits for the direct child with a bound; `Ok(None)` when the bound elapsed first.
    async fn wait_bounded(&mut self, bound: Duration) -> Result<Option<u8>, PortError> {
        match tokio::time::timeout(bound, self.inner.wait()).await {
            Ok(Ok(status)) => Ok(Some(exit_byte(status))),
            Ok(Err(error)) => Err(classify_spawn_error(error)),
            Err(_) => Ok(None),
        }
    }
}

impl Child for ProcessChild {
    fn id(&self) -> u32 {
        self.pid
    }

    fn wait(&mut self) -> BoxFuture<'_, Result<u8, PortError>> {
        Box::pin(async move {
            self.inner
                .wait()
                .await
                .map(exit_byte)
                .map_err(classify_spawn_error)
        })
    }

    fn kill_tree(&mut self, bound: Duration) -> BoxFuture<'_, Result<(), PortError>> {
        Box::pin(async move {
            if self.pid == 0 {
                return Ok(());
            }
            // One deadline covers the termination helper and the wait (RFC 0269 §7 step 1).
            let deadline = Instant::now() + bound;
            // Windows: `taskkill /T /F` is one forced pass over the whole tree.
            #[cfg(windows)]
            {
                if !terminate_tree(self.pid, true, deadline).await {
                    return Err(PortError::TimedOut);
                }
                return match self
                    .wait_bounded(deadline.saturating_duration_since(Instant::now()))
                    .await?
                {
                    Some(_) => Ok(()),
                    None => Err(PortError::TimedOut),
                };
            }
            // Unix: `TERM` the group first, `KILL` it when the first half of the bound passes.
            // The reaped leader is not the tree: a descendant that ignores `TERM` keeps the group
            // alive, so the `KILL` goes out even when the leader is already gone.
            #[cfg(unix)]
            {
                if !terminate_tree(self.group, false, deadline).await {
                    return Err(PortError::TimedOut);
                }
                let graceful = bound / 2;
                let leader_gone = self
                    .wait_bounded(graceful.min(deadline.saturating_duration_since(Instant::now())))
                    .await?
                    .is_some();
                if !terminate_tree(self.group, true, deadline).await {
                    return Err(PortError::TimedOut);
                }
                if leader_gone {
                    // `KILL` is asynchronous: a descendant can still be tearing down. Wait,
                    // within the same deadline, until the group has no member left.
                    return if group_is_gone(self.group, deadline).await {
                        Ok(())
                    } else {
                        Err(PortError::TimedOut)
                    };
                }
                match self
                    .wait_bounded(deadline.saturating_duration_since(Instant::now()))
                    .await?
                {
                    Some(_) => Ok(()),
                    None => Err(PortError::TimedOut),
                }
            }
        })
    }

    fn detach(self: Box<Self>) {
        // `kill_on_drop` is what makes every error path safe; a healthy child must survive the
        // Supervisor's exit, so the handle is leaked on purpose instead of being dropped.
        std::mem::forget(self);
    }
}

/// Polls `kill -0 -- -<group>` until the helper reports `ESRCH` (no such process) or `deadline`
/// passes. A group that still has a member — even one the leader left behind — keeps answering.
#[cfg(unix)]
async fn group_is_gone(group: u32, deadline: Instant) -> bool {
    loop {
        // One budget for the helper and the poll: a stalled `kill` never outlives the deadline
        // `kill_tree` was given, and no probe starts once it has passed.
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        let probe_bound = remaining.min(Duration::from_secs(2));
        let mut command = Command::new(kill_program());
        command
            .env_clear()
            .args(["-0", "--", &format!("-{group}")])
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        let gone = match command.spawn() {
            Err(_) => return false,
            Ok(mut helper) => match tokio::time::timeout(probe_bound, helper.wait()).await {
                Ok(Ok(status)) => !status.success(),
                _ => return false,
            },
        };
        if gone {
            return true;
        }
        let pause = deadline.saturating_duration_since(Instant::now());
        if pause.is_zero() {
            return false;
        }
        tokio::time::sleep(pause.min(Duration::from_millis(20))).await;
    }
}

/// Signals the whole tree: `taskkill /T /F` on Windows (AGENTS.md invariant 8), the process group
/// on Unix. The helper receives only `PATH` and, on Windows, `SystemRoot`. If the helper
/// cannot start or outlives the deadline, the caller must refuse a reset.
#[allow(unused_variables)]
async fn terminate_tree(target: u32, force: bool, deadline: Instant) -> bool {
    terminate_tree_with(kill_program(), target, force, deadline).await
}

/// `terminate_tree` with an explicit helper program, so the "helper cannot be started" path is
/// testable without touching the test process's environment.
#[allow(unused_variables)]
async fn terminate_tree_with(
    program: std::path::PathBuf,
    target: u32,
    force: bool,
    deadline: Instant,
) -> bool {
    let mut command = tokio::process::Command::new(program);
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command.kill_on_drop(true);
    #[cfg(windows)]
    {
        // An absolute path locates taskkill.exe, but it also needs SystemRoot
        // to load system modules after env_clear(). Keep child_env separate.
        if let Some(root) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", root);
        }
        command.args(["/T", "/F", "/PID", &target.to_string()]);
    }
    #[cfg(unix)]
    command.args([
        if force { "-KILL" } else { "-TERM" },
        "--",
        &format!("-{target}"),
    ]);
    let mut helper = match command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(helper) => helper,
        Err(_) => return false,
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    tokio::time::timeout(remaining, helper.wait()).await.is_ok()
}

/// `taskkill.exe` from `%SystemRoot%\System32`, so it is found even without `PATH`.
#[cfg(windows)]
fn kill_program() -> std::path::PathBuf {
    match std::env::var_os("SystemRoot") {
        Some(root) => std::path::PathBuf::from(root)
            .join("System32")
            .join("taskkill.exe"),
        None => std::path::PathBuf::from("taskkill.exe"),
    }
}

#[cfg(unix)]
fn kill_program() -> std::path::PathBuf {
    std::path::PathBuf::from("kill")
}

#[cfg(all(test, unix))]
mod tests {
    use super::{Duration, Instant, terminate_tree_with};

    /// A helper that cannot be started leaves the tree untouched: the result must say so
    /// (`false`) so the rollback refuses the reset instead of assuming the child is gone.
    #[tokio::test]
    async fn a_helper_that_cannot_be_started_is_reported_as_not_terminated() {
        let missing = std::env::temp_dir().join("octog-no-such-kill-helper");
        let terminated = terminate_tree_with(
            missing,
            std::process::id(),
            true,
            Instant::now() + Duration::from_secs(5),
        )
        .await;
        assert!(
            !terminated,
            "an unstarted helper proves nothing about the tree"
        );
    }
}

fn classify_spawn_error(error: std::io::Error) -> PortError {
    match error.kind() {
        std::io::ErrorKind::NotFound => PortError::NotFound,
        std::io::ErrorKind::PermissionDenied => PortError::Io,
        std::io::ErrorKind::TimedOut => PortError::TimedOut,
        std::io::ErrorKind::ConnectionRefused => PortError::Refused,
        _ => PortError::Io,
    }
}

/// The exit code as a byte; a process ended by a signal has none and reports `1` (RFC 0269 §4a).
fn exit_byte(status: ExitStatus) -> u8 {
    status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .unwrap_or(1)
}
