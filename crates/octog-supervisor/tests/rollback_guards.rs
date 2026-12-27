// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! The rollback guards of RFC 0269 §7 with scripted Port adapters: a child tree that cannot be
//! stopped, a cancellation that lands during termination or during the rebuild, the probe
//! deadline, and the exit code after a rollback.

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::{
    Repo, child_command, free_port, kill_process, parse, path, pid_from, process_alive,
    rebuild_command,
};
use octog_supervisor::adapters::anchor::FileAnchorStore;
use octog_supervisor::adapters::clock::SystemClock;
use octog_supervisor::adapters::git::CliGitCheckout;
use octog_supervisor::adapters::probe::ReqwestProber;
use octog_supervisor::adapters::process::TokioProcessRunner;
use octog_supervisor::bootstrap::run::{self, EnvLookup, RunOutcome};
use octog_supervisor::contracts::{
    BoxFuture, Child, GitCheckout, PortError, ProcessRunner, SpawnRequest, WorktreeStatus,
};
use octog_supervisor::domain::decision::{
    RollbackEligibility, RollbackTrace, StopReason, SupervisorConfig,
};
use tokio_util::sync::CancellationToken;

/// How a scripted child answers `kill_tree`.
#[derive(Clone)]
enum KillScript {
    /// The tree cannot be stopped: `Err(TimedOut)`, nothing is signalled.
    Fails,
    /// Cancel during the real child's termination, before the reset.
    CancelOnKill(CancellationToken),
    /// Cancel when the supervisor starts waiting on the hanging rebuild.
    CancelOnWait {
        cancel: CancellationToken,
        killed: Arc<AtomicBool>,
    },
}

/// The real child with a scripted `kill_tree`.
struct ScriptedChild {
    inner: Option<Box<dyn Child>>,
    script: KillScript,
}

impl Child for ScriptedChild {
    fn id(&self) -> u32 {
        self.inner.as_ref().map_or(0, |inner| inner.id())
    }

    fn wait(&mut self) -> BoxFuture<'_, Result<u8, PortError>> {
        match self.inner.as_mut() {
            Some(inner) => inner.wait(),
            None => Box::pin(async {
                if let KillScript::CancelOnWait { cancel, .. } = &self.script {
                    cancel.cancel();
                }
                std::future::pending().await
            }),
        }
    }

    fn kill_tree(&mut self, bound: Duration) -> BoxFuture<'_, Result<(), PortError>> {
        Box::pin(async move {
            match &self.script {
                KillScript::Fails => Err(PortError::TimedOut),
                KillScript::CancelOnKill(cancel) => {
                    cancel.cancel();
                    match self.inner.as_mut() {
                        Some(inner) => inner.kill_tree(bound).await,
                        None => Ok(()),
                    }
                }
                KillScript::CancelOnWait { killed, .. } => {
                    killed.store(true, Ordering::SeqCst);
                    Ok(())
                }
            }
        })
    }

    fn detach(self: Box<Self>) {
        if let Some(inner) = self.inner {
            inner.detach();
        }
    }
}

/// The real runner, with the first spawned child (or the rebuild) scripted.
struct ScriptedRunner {
    child: Option<KillScript>,
    rebuild: Option<KillScript>,
    spawns: Arc<AtomicUsize>,
}

impl ProcessRunner for ScriptedRunner {
    fn spawn(&self, request: &SpawnRequest) -> Result<Box<dyn Child>, PortError> {
        self.spawns.fetch_add(1, Ordering::SeqCst);
        let is_rebuild = request.args.iter().any(|arg| arg == "rebuild");
        let script = if is_rebuild {
            self.rebuild.clone()
        } else {
            self.child.clone()
        };
        match (script, is_rebuild) {
            (Some(script @ KillScript::CancelOnWait { .. }), true) => Ok(Box::new(ScriptedChild {
                inner: None,
                script,
            })),
            (Some(script), _) => Ok(Box::new(ScriptedChild {
                inner: Some(TokioProcessRunner.spawn(request)?),
                script,
            })),
            (None, _) => TokioProcessRunner.spawn(request),
        }
    }
}

/// The real Git checkout, counting the one write.
struct CountingGit {
    inner: CliGitCheckout,
    resets: Arc<AtomicUsize>,
}

impl GitCheckout for CountingGit {
    fn head(&self) -> Result<String, PortError> {
        self.inner.head()
    }

    fn first_parent(&self) -> Result<Option<String>, PortError> {
        self.inner.first_parent()
    }

    fn status(&self) -> Result<WorktreeStatus, PortError> {
        self.inner.status()
    }

    fn toplevel(&self) -> Result<PathBuf, PortError> {
        self.inner.toplevel()
    }

    fn reset_hard(&self, commit: &str) -> Result<(), PortError> {
        self.resets.fetch_add(1, Ordering::SeqCst);
        self.inner.reset_hard(commit)
    }
}

async fn supervise_guarded(
    config: &SupervisorConfig,
    repo: &Repo,
    runner: &ScriptedRunner,
    resets: &Arc<AtomicUsize>,
    cancel: &CancellationToken,
) -> RunOutcome {
    let env = repo.environment();
    let lookup = common::lookup(&env);
    run::run(
        config,
        &lookup as EnvLookup<'_>,
        runner,
        &ReqwestProber::new().expect("prober"),
        &CountingGit {
            inner: CliGitCheckout::new(&config.checkout),
            resets: resets.clone(),
        },
        &FileAnchorStore::new(&PathBuf::from(&env["OCTOG_DATA_DIR"])),
        &SystemClock,
        cancel,
    )
    .await
}

/// A foreign child at the candidate commit with a valid anchor: the rollback is eligible.
fn eligible(repo: &Repo, extra: &str) -> SupervisorConfig {
    let bind = format!("127.0.0.1:{}", free_port());
    parse(&common::config_text(
        repo,
        &bind,
        &child_command("foreign", &repo.candidate, &bind, extra),
        &rebuild_command(&repo.temp.path().join("marker")),
    ))
}

#[tokio::test]
async fn d04d_a_child_tree_that_cannot_be_stopped_refuses_the_reset() {
    let repo = Repo::new();
    repo.write_anchor();
    let pidfile = repo.temp.path().join("pid");
    let config = eligible(&repo, &format!("--pidfile {}", path(&pidfile)));
    let resets = Arc::new(AtomicUsize::new(0));
    let runner = ScriptedRunner {
        child: Some(KillScript::Fails),
        rebuild: None,
        spawns: Arc::new(AtomicUsize::new(0)),
    };
    let outcome =
        supervise_guarded(&config, &repo, &runner, &resets, &CancellationToken::new()).await;
    kill_process(pid_from(&pidfile));
    assert_eq!(
        outcome.state.stop_reason(),
        Some(&StopReason::RollbackFailed(
            RollbackEligibility::ChildNotStopped
        ))
    );
    assert_eq!(outcome.exit_code, run::EXIT_ROLLBACK_FAILED);
    assert_eq!(
        resets.load(Ordering::SeqCst),
        0,
        "the reset is never issued"
    );
    assert_eq!(repo.head(), repo.candidate, "the checkout is untouched");
    // The attempt consumed the one rollback of this run although nothing was reset.
    assert_eq!(outcome.diagnostics.counters.rollbacks, 1);
    assert_eq!(outcome.diagnostics.reason, "ChildNotStopped");
}

#[tokio::test]
async fn d04e_a_cancellation_during_child_termination_refuses_the_reset() {
    let repo = Repo::new();
    repo.write_anchor();
    let pidfile = repo.temp.path().join("pid");
    let config = eligible(&repo, &format!("--pidfile {}", path(&pidfile)));
    let cancel = CancellationToken::new();
    let resets = Arc::new(AtomicUsize::new(0));
    let runner = ScriptedRunner {
        child: Some(KillScript::CancelOnKill(cancel.clone())),
        rebuild: None,
        spawns: Arc::new(AtomicUsize::new(0)),
    };
    let outcome = supervise_guarded(&config, &repo, &runner, &resets, &cancel).await;
    assert_eq!(outcome.state.stop_reason(), Some(&StopReason::Cancelled));
    assert_eq!(outcome.exit_code, run::EXIT_CANCELLED);
    assert_eq!(
        resets.load(Ordering::SeqCst),
        0,
        "the reset is never issued"
    );
    assert_eq!(repo.head(), repo.candidate, "the checkout is untouched");
}

#[tokio::test]
async fn d04f_a_cancellation_during_the_rebuild_kills_it_and_never_restarts() {
    let repo = Repo::new();
    repo.write_anchor();
    let killed = Arc::new(AtomicBool::new(false));
    let config = eligible(&repo, "");
    let resets = Arc::new(AtomicUsize::new(0));
    let spawns = Arc::new(AtomicUsize::new(0));
    let cancel = CancellationToken::new();
    let runner = ScriptedRunner {
        child: None,
        rebuild: Some(KillScript::CancelOnWait {
            cancel: cancel.clone(),
            killed: killed.clone(),
        }),
        spawns: spawns.clone(),
    };
    let started = Instant::now();
    let outcome = supervise_guarded(&config, &repo, &runner, &resets, &cancel).await;
    assert_eq!(
        outcome.state.stop_reason(),
        Some(&StopReason::Cancelled),
        "{:?}",
        outcome.diagnostics
    );
    assert_eq!(outcome.exit_code, run::EXIT_CANCELLED);
    assert!(started.elapsed() < Duration::from_secs(10), "bounded");
    assert!(killed.load(Ordering::SeqCst), "the rebuild tree is killed");
    assert_eq!(
        spawns.load(Ordering::SeqCst),
        2,
        "the child and the rebuild only: no restart after a cancel"
    );
    assert_eq!(
        resets.load(Ordering::SeqCst),
        1,
        "the reset preceded the rebuild"
    );
    assert_eq!(outcome.diagnostics.counters.restarts, 0);
}

#[tokio::test]
async fn d08b_a_child_unhealthy_after_the_rollback_stops_with_23() {
    let repo = Repo::new();
    repo.write_anchor();
    let marker = repo.temp.path().join("marker");
    let (bind, port) = common::reserved_port();
    // The rebuild writes the marker: the restarted child then stops answering, so the restart
    // times out after the rollback.
    let text = common::config_text(
        &repo,
        &bind,
        &child_command(
            "foreign-then-hang",
            &repo.stable,
            &bind,
            &format!("--marker {}", path(&marker)),
        ),
        &rebuild_command(&marker),
    );
    drop(port);
    let outcome = common::supervise(&parse(&text), &repo.environment()).await;
    assert!(
        marker.exists(),
        "the rebuild wrote the marker: {:?}",
        outcome.diagnostics
    );
    assert_eq!(
        outcome.state.stop_reason(),
        Some(&StopReason::UnhealthyAfterRollback(
            octog_supervisor::domain::decision::ExitClass::UnhealthyTimeout
        )),
        "{:?}",
        outcome.diagnostics
    );
    assert_eq!(outcome.exit_code, run::EXIT_UNHEALTHY_AFTER_ROLLBACK);
    assert_eq!(outcome.diagnostics.rollback, RollbackTrace::RolledBack);
    assert_eq!(repo.head(), repo.stable);
}

#[tokio::test]
async fn d10b_the_probe_deadline_bounds_the_interval_wait_and_the_request() {
    let repo = Repo::new();
    let pidfile = repo.temp.path().join("pid");
    let (bind, port) = common::reserved_port();
    let text = common::config_text(
        &repo,
        &bind,
        &child_command("hang", "", &bind, &format!("--pidfile {}", path(&pidfile))),
        &rebuild_command(&repo.temp.path().join("marker")),
    )
    .replace("deadline_millis = 4000", "deadline_millis = 1500")
    .replace("interval_millis = 100", "interval_millis = 60000");
    drop(port);
    let started = Instant::now();
    let outcome = common::supervise(&parse(&text), &repo.environment()).await;
    let elapsed = started.elapsed();
    assert_eq!(
        outcome.state.stop_reason(),
        Some(&StopReason::Verdict(
            octog_supervisor::domain::decision::ExitClass::UnhealthyTimeout
        )),
        "{:?}",
        outcome.diagnostics
    );
    assert_eq!(outcome.exit_code, run::EXIT_UNHEALTHY_TIMEOUT);
    assert!(
        elapsed < Duration::from_secs(10),
        "a 60 s interval must not outlive the 1.5 s deadline: {elapsed:?}"
    );
    let pid = pid_from(&pidfile);
    assert!(
        common::eventually(|| !process_alive(pid)),
        "the child is gone"
    );
}
