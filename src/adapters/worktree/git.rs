// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Git Worktree adapter for Task isolation and approval-state validation.

use std::{
    io,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use crate::contracts::errors::StorageError;
use crate::contracts::models::TaskId;
use crate::contracts::orchestration::{ChildWorktrees, WorktreeRecord, WorktreeRecordStore};
use crate::contracts::ports::{
    WorktreeSnapshot, WorktreeStatePort, WorktreeStateValidator, WorktreeValidation,
};
use crate::kernel::json_digest::canonical_sha256;

/// A controller-owned Git Worktree allocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitWorktree {
    /// Absolute worktree path.
    pub path: PathBuf,
    /// Branch checked out in the worktree.
    pub branch: String,
}

/// Creates and validates Git Worktrees for Tasks.
#[derive(Clone)]
pub struct GitWorktreeAdapter {
    source: PathBuf,
    root: PathBuf,
}

impl GitWorktreeAdapter {
    /// The source repository every Worktree of this adapter is created from.
    pub(super) fn source(&self) -> PathBuf {
        self.source.clone()
    }

    /// Creates a new adapter rooted under the configured data directory.
    pub fn new(source: impl Into<PathBuf>, root: impl Into<PathBuf>) -> Self {
        Self {
            source: source.into(),
            root: root.into(),
        }
    }

    /// Creates a Task-owned worktree and branch.
    pub fn create(&self, task_id: &str, branch: &str) -> Result<GitWorktree, StorageError> {
        self.create_at(task_id, branch, None)
    }

    /// Creates a Task-owned worktree and branch starting at `start_point`
    /// (the source `HEAD` when `None`).
    ///
    /// Enforcement point: `start_point` must be a full 40-hex commit id, so no revision
    /// range, option-like string or branch name can reach Git through this path.
    pub fn create_at(
        &self,
        task_id: &str,
        branch: &str,
        start_point: Option<&str>,
    ) -> Result<GitWorktree, StorageError> {
        validate_task_id(task_id)?;
        validate_branch(branch)?;
        let path = self.root.join(task_id);
        if path.exists() {
            return Err(StorageError::Conflict {
                resource: format!("worktree {task_id}"),
            });
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(unavailable)?;
        }
        let mut arguments = vec!["worktree", "add", "-b", branch];
        let path_text = path.to_string_lossy();
        arguments.push(&path_text);
        // `git worktree add [-b <branch>] <path> [<commit-ish>]`: the start point follows the path.
        if let Some(start_point) = start_point {
            if !crate::contracts::evolution::is_sha256_hex(start_point) {
                return Err(StorageError::Corrupt {
                    reason: "worktree start point must be a 40-hex commit id".to_string(),
                });
            }
            // The object itself must be a commit: `worktree add` accepts an annotated
            // tag object id as well, and the resulting `HEAD` would not be the id asked for.
            let is_commit = git_output(&self.source, &["cat-file", "-t", start_point])
                .map(|kind| kind.trim() == "commit")
                .unwrap_or(false);
            if !is_commit {
                return Err(StorageError::Corrupt {
                    reason: "worktree start point must name a commit object".to_string(),
                });
            }
            arguments.push(start_point);
        }
        run_git(&self.source, &arguments)?;
        if let Err(error) = self.verify_gitfile(&path) {
            let _ = run_git(&self.source, &["worktree", "prune"]);
            return Err(error);
        }
        Ok(GitWorktree {
            path,
            branch: branch.to_string(),
        })
    }

    /// Removes a worktree only when its recorded work is committed.
    pub fn remove(&self, worktree: &GitWorktree) -> Result<(), StorageError> {
        self.verify_gitfile(&worktree.path)?;
        if self.has_uncommitted_changes(&worktree.path)? {
            return Err(StorageError::PreconditionFailed {
                reason: "worktree has uncommitted changes".to_string(),
            });
        }
        run_git(
            &self.source,
            &["worktree", "remove", &worktree.path.to_string_lossy()],
        )
    }

    fn verify_gitfile(&self, path: &Path) -> Result<(), StorageError> {
        let dotgit = path.join(".git");
        let text = std::fs::read_to_string(&dotgit).map_err(unavailable)?;
        let target =
            text.strip_prefix("gitdir:")
                .map(str::trim)
                .ok_or_else(|| StorageError::Corrupt {
                    reason: format!("invalid .git file in {}", path.display()),
                })?;
        let target = if Path::new(target).is_absolute() {
            PathBuf::from(target)
        } else {
            path.join(target)
        };
        let target = std::fs::canonicalize(&target).map_err(unavailable)?;
        let worktrees = std::fs::canonicalize(self.source.join(".git").join("worktrees"))
            .map_err(unavailable)?;
        if !target.starts_with(&worktrees) {
            return Err(StorageError::Corrupt {
                reason: format!("worktree gitdir escapes {}", worktrees.display()),
            });
        }
        Ok(())
    }

    fn has_uncommitted_changes(&self, path: &Path) -> Result<bool, StorageError> {
        let output = git_output(path, &["status", "--porcelain=v1"])?;
        Ok(!output.trim().is_empty())
    }
}

#[async_trait]
impl WorktreeStatePort for GitWorktreeAdapter {
    async fn snapshot(&self, workdir: String) -> Result<WorktreeSnapshot, StorageError> {
        let path = Path::new(&workdir);
        self.verify_gitfile(path)?;
        let head = git_output(path, &["rev-parse", "HEAD"])?.trim().to_string();
        let status = git_output(path, &["status", "--porcelain=v1", "--untracked-files=all"])?;
        let mut hasher = Sha256::new();
        hasher.update(head.as_bytes());
        for line in status.lines() {
            hasher.update(line.as_bytes());
        }
        let clean = status.trim().is_empty();
        Ok(WorktreeSnapshot {
            head,
            state_hash: {
                let digest = hasher.finalize();
                digest.iter().map(|byte| format!("{byte:02x}")).collect()
            },
            clean,
        })
    }
}

#[async_trait]
impl WorktreeStateValidator for GitWorktreeAdapter {
    async fn validate(
        &self,
        expected: &WorktreeSnapshot,
        workdir: String,
    ) -> Result<WorktreeValidation, StorageError> {
        let current = self.snapshot(workdir).await?;
        if current == *expected {
            Ok(WorktreeValidation::Match)
        } else {
            Ok(WorktreeValidation::Mismatch)
        }
    }
}

pub(super) fn run_git(root: &Path, arguments: &[&str]) -> Result<(), StorageError> {
    git_output(root, arguments).map(|_| ())
}

/// Why a hardened Git invocation produced no output. Callers that only need a storage
/// error keep using [`git_output`]; a caller that must tell an environment failure (Git not
/// runnable) from a repository answer (Git exited non-zero) uses [`git_output_classified`].
#[derive(Debug)]
pub(crate) enum GitCommandError {
    /// Git could not be started, or its isolated configuration could not be prepared.
    NotRunnable(io::Error),
    /// Git ran and exited non-zero; `stderr_summary` is its trimmed stderr.
    Exited {
        /// Trimmed stderr of the failed command.
        stderr_summary: String,
    },
}

impl GitCommandError {
    /// The storage error every caller outside the composition preflight sees.
    fn into_storage_error(self, arguments: &[&str]) -> StorageError {
        match self {
            GitCommandError::NotRunnable(error) => unavailable(error),
            GitCommandError::Exited { stderr_summary } => StorageError::Unavailable {
                reason: format!("git {} failed: {}", arguments.join(" "), stderr_summary),
            },
        }
    }
}

/// Reads the stdout of one hardened Git invocation run in `root`.
pub(crate) fn git_output(root: &Path, arguments: &[&str]) -> Result<String, StorageError> {
    git_output_classified(root, arguments).map_err(|error| error.into_storage_error(arguments))
}

/// [`git_output`] with the failure kept as a [`GitCommandError`].
pub(crate) fn git_output_classified(
    root: &Path,
    arguments: &[&str],
) -> Result<String, GitCommandError> {
    let mut command = git_command(root).map_err(|error| {
        // The isolated configuration could not be prepared: an environment failure whose
        // original reason is kept for the storage error.
        GitCommandError::NotRunnable(io::Error::other(match error {
            StorageError::Unavailable { reason } => reason,
            other => other.to_string(),
        }))
    })?;
    command.args(arguments);
    let output = command.output().map_err(GitCommandError::NotRunnable)?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        Err(GitCommandError::Exited {
            stderr_summary: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        })
    }
}

/// Builds a Git command for `root` with prompts, hooks, system and global configuration
/// disabled and the environment cleared down to an explicit allow-list.
pub(super) fn git_command(root: &Path) -> Result<Command, StorageError> {
    let hooks = empty_hooks_dir()?;
    let git_config = empty_git_config()?;
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            &format!("core.hooksPath={}", hooks.display()),
            "-c",
            "core.fsmonitor=false",
            "-c",
            "commit.gpgsign=false",
        ])
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", git_config);
    Ok(command)
}

fn empty_hooks_dir() -> Result<PathBuf, StorageError> {
    let path = std::env::temp_dir().join(format!("octog-git-hooks-{}", std::process::id()));
    std::fs::create_dir_all(&path).map_err(unavailable)?;
    Ok(path)
}

fn empty_git_config() -> Result<PathBuf, StorageError> {
    let path = std::env::temp_dir().join(format!("octog-git-config-{}", std::process::id()));
    std::fs::write(&path, []).map_err(unavailable)?;
    Ok(path)
}

fn validate_task_id(task_id: &str) -> Result<(), StorageError> {
    let valid = !task_id.is_empty()
        && task_id.len() <= 128
        && task_id
            .chars()
            .all(|char| char.is_ascii_alphanumeric() || matches!(char, '-' | '_'));
    if valid {
        Ok(())
    } else {
        Err(StorageError::Corrupt {
            reason: format!("invalid task id '{task_id}'"),
        })
    }
}

fn validate_branch(branch: &str) -> Result<(), StorageError> {
    let invalid = branch.is_empty()
        || branch.starts_with('-')
        || branch.contains("..")
        || branch
            .chars()
            .any(|char| matches!(char, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\'));
    if invalid {
        Err(StorageError::Corrupt {
            reason: format!("invalid worktree branch '{branch}'"),
        })
    } else {
        Ok(())
    }
}

fn unavailable(error: std::io::Error) -> StorageError {
    StorageError::Unavailable {
        reason: error.to_string(),
    }
}

/// A `GitWorktreeAdapter` bound to a durable record store: the `ChildWorktrees` Port.
///
/// Allocation is idempotent per child Task (RFC D6). A valid ID reuses its recorded
/// allocation regardless of `head`. New branches are derived from the child ID.
pub struct GitChildWorktrees {
    adapter: GitWorktreeAdapter,
    records: Arc<dyn WorktreeRecordStore>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl GitChildWorktrees {
    /// Binds a Git adapter to its record store and clock.
    pub fn new(
        adapter: GitWorktreeAdapter,
        records: Arc<dyn WorktreeRecordStore>,
        clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Self {
        Self {
            adapter,
            records,
            clock,
        }
    }
}

#[async_trait]
impl ChildWorktrees for GitChildWorktrees {
    async fn ensure(
        &self,
        child_task_id: &TaskId,
        head: Option<&str>,
    ) -> Result<String, StorageError> {
        // A legacy row remains readable for recovery, but its path can only be
        // handed to a worker under a valid child ID.
        if !child_task_id.is_valid() {
            return Err(StorageError::Corrupt {
                reason: "invalid child task id".to_string(),
            });
        }
        if let Some(record) = self.records.get(child_task_id).await? {
            return Ok(record.path);
        }
        // Task IDs may contain dots, differ only in case or span 255 bytes. Use one
        // bounded component for both Git names. The leading '_' separates it from
        // legacy Task IDs, whose recorded paths and branches still take precedence.
        let digest = canonical_sha256(&serde_json::json!(child_task_id.as_str()));
        let component = format!("_child-{digest}");
        let branch = format!("octog/child/{component}");
        let worktree = self.adapter.create_at(&component, &branch, head)?;
        self.records
            .insert(
                child_task_id,
                WorktreeRecord {
                    path: worktree.path.to_string_lossy().to_string(),
                    branch,
                },
                head.unwrap_or_default(),
                (self.clock)(),
            )
            .await?;
        Ok(worktree.path.to_string_lossy().to_string())
    }

    async fn exists(&self, child_task_id: &TaskId) -> Result<bool, StorageError> {
        Ok(self.records.get(child_task_id).await?.is_some())
    }

    async fn state_of(
        &self,
        child_task_id: &TaskId,
    ) -> Result<crate::contracts::ports::WorktreeSnapshot, StorageError> {
        let record = self.records.get(child_task_id).await?.ok_or_else(|| {
            StorageError::PreconditionFailed {
                reason: format!("no worktree is allocated for {child_task_id}"),
            }
        })?;
        WorktreeStatePort::snapshot(&self.adapter, record.path).await
    }

    async fn remove(&self, child_task_id: &TaskId) -> Result<(), StorageError> {
        let Some(record) = self.records.get(child_task_id).await? else {
            return Ok(());
        };
        self.adapter.remove(&GitWorktree {
            path: PathBuf::from(&record.path),
            branch: record.branch,
        })?;
        self.records.delete(child_task_id).await
    }
}
