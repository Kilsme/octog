// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Local worker launcher of child Tasks (RFC 0006 §2.2, C-18).
//!
//! Spawns the harness launcher with the child-process boundary of AGENTS.md invariant 8:
//! `env_clear()` + an explicit allowlist, the child's own worktree as its working directory and
//! its own process group so the whole tree can be reclaimed. The process identity returned to
//! the runtime is whatever the platform can prove (Linux: the `/proc` start time; elsewhere an
//! empty identity, which keeps the worker's stop **unconfirmed** rather than guessing).

use std::sync::Arc;

use async_trait::async_trait;

use crate::adapters::engines::acp::config::resolve_executable;
use crate::adapters::mcp::proxy::kill_process_tree;
use crate::adapters::storage::sqlite::orchestration::process_start;
use crate::contracts::errors::StorageError;
use crate::contracts::orchestration::{LaunchCommand, LaunchedWorker, WorkerLauncher};

/// Host variables a worker keeps after `env_clear()` (AGENTS.md invariant 8).
const HOST_ENV_ALLOWLIST: &[&str] = &["PATH", "LANG", "LC_ALL", "TERM"];

/// Windows-only host variables a worker keeps after `env_clear()`.
#[cfg(windows)]
const WINDOWS_ENV_ALLOWLIST: &[&str] = &[
    "SYSTEMROOT",
    "COMSPEC",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
];

/// Live children by pid, so `terminate` reaches the handle whose tree must be reclaimed.
type LiveChildren =
    Arc<std::sync::Mutex<std::collections::HashMap<u32, (String, tokio::process::Child)>>>;

/// Launches harness commands as isolated local processes.
pub struct LocalWorkerLauncher {
    commands: Arc<std::collections::BTreeMap<String, LaunchCommand>>,
    live: LiveChildren,
}

impl LocalWorkerLauncher {
    /// Builds a launcher over the resolved commands of every enabled harness.
    pub fn new(commands: impl IntoIterator<Item = (String, LaunchCommand)>) -> Self {
        Self {
            commands: Arc::new(commands.into_iter().collect()),
            live: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        }
    }

    /// Builds a launcher over the descriptors of every enabled harness plugin.
    pub fn from_plugins(
        descriptors: impl IntoIterator<Item = crate::contracts::harness::HarnessDescriptor>,
    ) -> Self {
        Self::new(descriptors.into_iter().map(|descriptor| {
            (
                descriptor.id.clone(),
                LaunchCommand {
                    executable: descriptor.command.clone(),
                    arguments: descriptor.args.clone(),
                    env_allowlist: descriptor.env_allowlist.clone(),
                    vendor: descriptor.vendor.clone(),
                },
            )
        }))
    }
}

impl std::fmt::Debug for LocalWorkerLauncher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalWorkerLauncher")
            .field("harnesses", &self.commands.keys().collect::<Vec<_>>())
            .finish()
    }
}

#[async_trait]
impl WorkerLauncher for LocalWorkerLauncher {
    fn command_of(&self, harness_id: &str) -> Option<LaunchCommand> {
        self.commands.get(harness_id).cloned()
    }

    async fn launch(
        &self,
        command: &LaunchCommand,
        workdir: &str,
    ) -> Result<LaunchedWorker, StorageError> {
        let executable = resolve_executable(&command.executable).ok_or_else(|| {
            StorageError::PreconditionFailed {
                reason: format!(
                    "harness launcher `{}` is not an executable file on PATH",
                    command.executable
                ),
            }
        })?;
        let mut process = tokio::process::Command::new(executable);
        process.args(&command.arguments);
        process.env_clear();
        process.current_dir(workdir);
        process.kill_on_drop(true);
        process.stdin(std::process::Stdio::null());
        process.stdout(std::process::Stdio::null());
        process.stderr(std::process::Stdio::null());
        for key in HOST_ENV_ALLOWLIST {
            if let Some(value) = std::env::var_os(key) {
                process.env(key, value);
            }
        }
        #[cfg(windows)]
        for key in WINDOWS_ENV_ALLOWLIST {
            if let Some(value) = std::env::var_os(key) {
                process.env(key, value);
            }
        }
        for name in &command.env_allowlist {
            if let Some(value) = std::env::var_os(name) {
                process.env(name, value);
            }
        }
        #[cfg(unix)]
        process.process_group(0);

        let child = process.spawn().map_err(|error| StorageError::Unavailable {
            reason: format!("worker spawn failed: {error}"),
        })?;
        let pid = child.id().ok_or_else(|| StorageError::Unavailable {
            reason: "worker exited before its pid was known".to_string(),
        })?;
        // Recorded before anything else can reap it: an unreadable start time leaves the
        // identity empty, and an empty identity never confirms a stop (C-18).
        let process_start = process_start(pid).unwrap_or_default();
        self.live
            .lock()
            .expect("live worker map")
            .insert(pid, (process_start.clone(), child));
        Ok(LaunchedWorker { pid, process_start })
    }

    async fn terminate(&self, worker: &LaunchedWorker) -> Result<(), StorageError> {
        // Persisted evidence can outlive this service. Only signal a matching live handle
        // owned by this launcher. The caller still has to confirm the whole tree stopped.
        let mut child = {
            let mut live = self.live.lock().expect("live worker map");
            let Some((start, _)) = live.get(&worker.pid) else {
                return Ok(());
            };
            if start != &worker.process_start {
                return Ok(());
            }
            live.remove(&worker.pid).expect("matched live worker").1
        };
        if matches!(child.try_wait(), Ok(None)) {
            kill_process_tree(Some(worker.pid));
            let _ = tokio::time::timeout(std::time::Duration::from_millis(500), child.wait()).await;
        }
        Ok(())
    }
}
