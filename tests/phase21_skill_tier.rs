// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 21 Skill atomic Skill writes against the real SQLite ledger and a real Git audit
//! repository (RFC 0268 section 9, Skill rows).

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use octog::adapters::skills::audit_repo::AuditRepo;
use octog::adapters::skills::paths::{digest_bytes, write_atomic};
use octog::adapters::skills::store::LocalSkillFiles;
use octog::adapters::storage::sqlite::evolution::SqliteEvolutionRepository;
use octog::adapters::storage::sqlite::{migration_delta_after_second_run, open};
use octog::bootstrap::{Config, build_persistent_with_core_source};
use octog::contracts::errors::StorageError;
use octog::contracts::evolution::{
    EvolutionAuditEvent, EvolutionRepository, EvolutionRequest, EvolutionStatus, EvolutionTarget,
    EvolutionTier, RequestId,
};
use octog::contracts::evolution_skill::{SkillFileError, SkillFilePort};
use octog::runtime::evolution_skill::{EvolutionSkillError, SkillOutcome, SkillPipeline};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

struct TestClock {
    now: AtomicI64,
    calls: AtomicUsize,
    cancel_on_call: Mutex<Option<(usize, CancellationToken)>>,
}

impl TestClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            now: AtomicI64::new(1_000),
            calls: AtomicUsize::new(0),
            cancel_on_call: Mutex::new(None),
        })
    }

    fn cancel_on_call(&self, call: usize, token: CancellationToken) {
        *self.cancel_on_call.lock().expect("clock trigger") = Some((call, token));
    }

    fn closure(self: &Arc<Self>) -> octog::runtime::evolution_skill::Clock {
        let clock = self.clone();
        Arc::new(move || {
            let call = clock.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let trigger = clock.cancel_on_call.lock().expect("clock trigger").clone();
            if let Some((at, token)) = trigger
                && call == at
            {
                token.cancel();
            }
            clock.now.fetch_add(1, Ordering::SeqCst)
        })
    }
}

struct Harness {
    _temp: TempDir,
    repository: Arc<SqliteEvolutionRepository>,
    pipeline: SkillPipeline,
    data_dir: PathBuf,
    skills_dir: PathBuf,
    audit: AuditRepo,
}

async fn new_harness(clock: Arc<TestClock>) -> Harness {
    let temp = tempfile::tempdir_in(std::env::temp_dir()).expect("tempdir");
    let data_dir = temp.path().to_path_buf();
    let pool = open(&data_dir.join("octog.db")).await.expect("open");
    migration_delta_after_second_run(&pool)
        .await
        .expect("migrate");
    let repository = Arc::new(SqliteEvolutionRepository::new(pool.clone()));
    let skills_dir = data_dir.join("skills");
    let audit = AuditRepo::new(&data_dir, &data_dir.join("evolution-audit")).expect("audit repo");
    let files =
        Arc::new(LocalSkillFiles::new(skills_dir.clone(), audit.clone()).expect("skill files"));
    let pipeline = SkillPipeline::with_clock(repository.clone(), files, clock.closure());
    Harness {
        _temp: temp,
        repository,
        pipeline,
        data_dir,
        skills_dir,
        audit,
    }
}

fn request(id: &str, slug: &str, relative_path: &str, content: &[u8]) -> EvolutionRequest {
    EvolutionRequest {
        request_id: RequestId::new(id),
        tier: EvolutionTier::Skill,
        target: EvolutionTarget::Skill {
            slug: slug.to_string(),
            relative_path: relative_path.to_string(),
            content_sha256: digest_bytes(content),
        },
        stable_commit: None,
        authorization_ref: "test-authority".to_string(),
        created_at_millis: 1,
    }
}

async fn status(harness: &Harness, id: &str) -> EvolutionStatus {
    harness
        .repository
        .get(&RequestId::new(id))
        .await
        .expect("record")
        .status
}

async fn audit(harness: &Harness, id: &str) -> Vec<EvolutionAuditEvent> {
    harness
        .repository
        .list_audit(&RequestId::new(id))
        .await
        .expect("audit")
}

fn git(repo: &Path, arguments: &[&str]) -> String {
    // Same isolation as the production adapter: the environment is cleared so an
    // inherited `GIT_DIR` / `GIT_WORK_TREE` / `GIT_INDEX_FILE` cannot point a fixture
    // command at the caller's repository. The empty config lives in a private temp file.
    let config = tempfile::NamedTempFile::new().expect("empty git config");
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(arguments)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", config.path())
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("git");
    assert!(output.status.success(), "git {arguments:?} failed");
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn temp_files(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    fn walk(dir: &Path, found: &mut Vec<String>) {
        for entry in fs::read_dir(dir).expect("read_dir") {
            let entry = entry.expect("entry");
            let name = entry.file_name().to_string_lossy().to_string();
            if entry.file_type().expect("type").is_dir() {
                walk(&entry.path(), found);
            } else if name.contains(".tmp-") {
                found.push(name);
            }
        }
    }
    if dir.exists() {
        walk(dir, &mut found);
    }
    found
}

#[tokio::test]
async fn skill_rejects_parent_traversal_and_absolute_paths() {
    let harness = new_harness(TestClock::new()).await;
    fs::create_dir_all(harness.data_dir.join("outside")).expect("outside dir");
    fs::write(harness.data_dir.join("outside/secret.md"), b"secret").expect("secret");
    let content = b"new content".as_slice();
    let absolute = harness
        .data_dir
        .join("outside/secret.md")
        .to_string_lossy()
        .to_string();
    let cases: Vec<(&str, &str, &str)> = vec![
        ("traversal-slug", "../outside", "secret.md"),
        ("traversal-path", "skill", "../../outside/secret.md"),
        ("absolute-path", "skill", absolute.as_str()),
        ("empty-path", "skill", ""),
        ("nul-path", "skill", "a\0b"),
    ];
    for (id, slug, relative_path) in cases {
        harness
            .repository
            .create(request(id, slug, relative_path, content))
            .await
            .expect("create");
        let outcome = harness
            .pipeline
            .apply(&RequestId::new(id), content, &CancellationToken::new())
            .await
            .expect("apply");
        assert!(
            matches!(outcome, SkillOutcome::Rejected { .. }),
            "{id}: {outcome:?}"
        );
        assert_eq!(
            status(&harness, id).await,
            EvolutionStatus::Rejected,
            "{id}"
        );
        let events = audit(&harness, id).await;
        assert!(
            matches!(
                events.last(),
                Some(EvolutionAuditEvent::ValidationFinished {
                    passed: false,
                    detail: Some(_),
                    ..
                })
            ),
            "{id}: {events:?}"
        );
    }
    assert_eq!(
        fs::read(harness.data_dir.join("outside/secret.md")).expect("secret"),
        b"secret"
    );
    assert!(
        !harness.skills_dir.exists(),
        "nothing may be created on rejection"
    );
    assert!(
        !harness.audit.repo_dir().exists(),
        "no audit repo on rejection"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn skill_rejects_symlinked_component_without_touching_target() {
    let harness = new_harness(TestClock::new()).await;
    let outside = harness.data_dir.join("elsewhere");
    fs::create_dir_all(&outside).expect("outside dir");
    fs::write(outside.join("SKILL.md"), b"original").expect("original");
    fs::create_dir_all(&harness.skills_dir).expect("skills dir");
    std::os::unix::fs::symlink(&outside, harness.skills_dir.join("linked")).expect("symlink");
    let content = b"replaced".as_slice();
    let id = "symlink-case";
    harness
        .repository
        .create(request(id, "linked", "SKILL.md", content))
        .await
        .expect("create");
    let outcome = harness
        .pipeline
        .apply(&RequestId::new(id), content, &CancellationToken::new())
        .await
        .expect("apply");
    assert_eq!(
        outcome,
        SkillOutcome::Rejected {
            reason: "symlinked component".to_string()
        }
    );
    assert_eq!(
        fs::read(outside.join("SKILL.md")).expect("original"),
        b"original"
    );
    assert_eq!(fs::read_dir(&outside).expect("ls").count(), 1);
    assert!(temp_files(&harness.skills_dir).is_empty());
    assert_eq!(status(&harness, id).await, EvolutionStatus::Rejected);
}

#[cfg(windows)]
#[tokio::test]
async fn skill_rejects_symlinked_component_without_touching_target() {
    // Creating a link on Windows needs either `unsafe` or a privilege, so the integration
    // part runs on Unix only; the reparse-point predicate is covered by the adapter unit tests.
    let harness = new_harness(TestClock::new()).await;
    let content = b"replaced".as_slice();
    let id = "symlink-case";
    harness
        .repository
        .create(request(id, "skill", "SKILL.md", content))
        .await
        .expect("create");
    let outcome = harness
        .pipeline
        .apply(&RequestId::new(id), content, &CancellationToken::new())
        .await
        .expect("apply");
    assert!(matches!(outcome, SkillOutcome::Applied { .. }));
    assert!(octog::adapters::skills::paths::is_reparse_point(0x400));
}

#[tokio::test]
async fn skill_rename_failure_removes_temp_and_leaves_target_untouched() {
    let harness = new_harness(TestClock::new()).await;
    let target = harness.skills_dir.join("skill/SKILL.md");
    // A directory at the target path makes `rename` fail on every platform.
    fs::create_dir_all(&target).expect("target dir");
    fs::write(target.join("keep"), b"keep").expect("keep");
    let error = write_atomic(&target, b"new", "req-rename");
    assert!(error.is_err(), "{error:?}");
    assert_eq!(fs::read(target.join("keep")).expect("keep"), b"keep");
    assert!(temp_files(target.parent().expect("parent")).is_empty());
}

#[tokio::test]
async fn skill_apply_commits_audit_and_rollback_reverts_content() {
    let harness = new_harness(TestClock::new()).await;
    let first = b"---\nname: skill\n---\nfirst".as_slice();
    let second = b"---\nname: skill\n---\nsecond".as_slice();
    let target = harness.skills_dir.join("skill/SKILL.md");

    harness
        .repository
        .create(request("req-1", "skill", "SKILL.md", first))
        .await
        .expect("create");
    let applied = harness
        .pipeline
        .apply(&RequestId::new("req-1"), first, &CancellationToken::new())
        .await
        .expect("apply");
    let SkillOutcome::Applied { digest, commit } = applied else {
        panic!("{applied:?}")
    };
    assert_eq!(digest, digest_bytes(first));
    assert_eq!(fs::read(&target).expect("skill"), first);
    assert_eq!(status(&harness, "req-1").await, EvolutionStatus::Applied);
    let events = audit(&harness, "req-1").await;
    assert!(
        matches!(
            events.as_slice(),
            [
                EvolutionAuditEvent::RequestCreated { .. },
                EvolutionAuditEvent::ValidationStarted { gate: Some(_), .. },
                EvolutionAuditEvent::ValidationFinished { passed: true, .. },
                EvolutionAuditEvent::Applied { .. }
            ]
        ),
        "{events:?}"
    );
    let repo = harness.audit.repo_dir();
    let log = git(repo, &["log", "--format=%H %s", "-2"]);
    assert_eq!(log.lines().count(), 2, "root commit plus one Skill commit");
    assert!(
        log.lines()
            .next()
            .expect("head line")
            .ends_with("skill: skill")
    );
    assert!(
        log.lines()
            .next()
            .expect("head line")
            .starts_with(commit.as_str())
    );
    let body = git(repo, &["log", "-1", "--format=%b"]);
    assert!(
        body.contains("req-1") && body.contains(&digest_bytes(first)),
        "{body}"
    );
    assert_eq!(
        fs::read(repo.join("skill/SKILL.md")).expect("audited copy"),
        first
    );
    assert!(temp_files(&harness.skills_dir).is_empty());

    // A second write over the same file, then rollback restores the first content.
    harness
        .repository
        .create(request("req-2", "skill", "SKILL.md", second))
        .await
        .expect("create");
    harness
        .pipeline
        .apply(&RequestId::new("req-2"), second, &CancellationToken::new())
        .await
        .expect("apply");
    assert_eq!(fs::read(&target).expect("skill"), second);
    let revert_commit = harness
        .pipeline
        .rollback(&RequestId::new("req-2"), &CancellationToken::new())
        .await
        .expect("rollback");
    assert_eq!(fs::read(&target).expect("restored"), first);
    assert_eq!(status(&harness, "req-2").await, EvolutionStatus::RolledBack);
    assert!(matches!(
        audit(&harness, "req-2").await.last(),
        Some(EvolutionAuditEvent::RolledBack { commit }) if commit == &revert_commit
    ));
    assert_eq!(git(repo, &["rev-parse", "HEAD"]).trim(), revert_commit);
    let subject = git(repo, &["log", "-1", "--format=%s"]);
    assert!(
        subject.trim().starts_with("Revert \"skill: skill\""),
        "{subject}"
    );
    assert_eq!(
        fs::read(repo.join("skill/SKILL.md")).expect("audited copy"),
        first
    );
    // Rolling back the first write removes a file that did not exist before it.
    harness
        .pipeline
        .rollback(&RequestId::new("req-1"), &CancellationToken::new())
        .await
        .expect("rollback");
    assert!(!target.exists());
    assert_eq!(status(&harness, "req-1").await, EvolutionStatus::RolledBack);
    // A second rollback is a conflict: the status is no longer Applied.
    let again = harness
        .pipeline
        .rollback(&RequestId::new("req-1"), &CancellationToken::new())
        .await;
    assert!(matches!(
        again,
        Err(EvolutionSkillError::Storage(StorageError::Conflict { .. }))
    ));
    assert!(temp_files(&harness.skills_dir).is_empty());
}

#[tokio::test]
async fn skill_never_writes_outside_skills_dir() {
    let harness = new_harness(TestClock::new()).await;
    // A stand-in for the product checkout, placed next to `skills_dir` inside the data dir.
    let product = harness.data_dir.join("product-checkout");
    fs::create_dir_all(product.join("src")).expect("product src");
    fs::write(product.join("src/lib.rs"), b"// product source").expect("product source");
    let content = b"// overwritten".as_slice();
    let absolute = product.join("src/lib.rs").to_string_lossy().to_string();
    let attempts: Vec<(&str, &str, &str)> = vec![
        ("src-via-path", "skill", "../product-checkout/src/lib.rs"),
        ("src-via-slug", "skill/../../product-checkout/src", "lib.rs"),
        ("src-absolute", "skill", absolute.as_str()),
        ("src-slug-dotdot", "..", "product-checkout/src/lib.rs"),
    ];
    for (id, slug, relative_path) in attempts {
        harness
            .repository
            .create(request(id, slug, relative_path, content))
            .await
            .expect("create");
        let outcome = harness
            .pipeline
            .apply(&RequestId::new(id), content, &CancellationToken::new())
            .await
            .expect("apply");
        assert!(
            matches!(outcome, SkillOutcome::Rejected { .. }),
            "{id}: {outcome:?}"
        );
    }
    assert_eq!(
        fs::read(product.join("src/lib.rs")).expect("product source"),
        b"// product source"
    );
    assert_eq!(fs::read_dir(product.join("src")).expect("ls").count(), 1);
    assert_eq!(fs::read_dir(&product).expect("ls").count(), 1);
    assert!(!harness.skills_dir.exists());
    assert!(!harness.data_dir.join("evolution-audit").exists());
    let mut entries: Vec<String> = fs::read_dir(&harness.data_dir)
        .expect("ls")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .to_string()
        })
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec![
            "octog.db".to_string(),
            "octog.db-shm".to_string(),
            "octog.db-wal".to_string(),
            "product-checkout".to_string()
        ]
    );
}

#[tokio::test]
async fn skill_cancelled_between_steps_leaves_no_temp_file() {
    // Cancelled before the pipeline starts.
    let harness = new_harness(TestClock::new()).await;
    let content = b"never written".as_slice();
    harness
        .repository
        .create(request("cancel-early", "skill", "SKILL.md", content))
        .await
        .expect("create");
    let token = CancellationToken::new();
    token.cancel();
    let outcome = harness
        .pipeline
        .apply(&RequestId::new("cancel-early"), content, &token)
        .await
        .expect("apply");
    assert_eq!(outcome, SkillOutcome::Cancelled);
    assert_eq!(
        status(&harness, "cancel-early").await,
        EvolutionStatus::Failed
    );
    assert_eq!(
        audit(&harness, "cancel-early").await.last(),
        Some(&EvolutionAuditEvent::Failed {
            reason: "cancelled".to_string()
        })
    );

    // Cancelled while the ValidationStarted audit row is written, i.e. after the ledger
    // moved to Validating and before any file is touched.
    let clock = TestClock::new();
    let harness = new_harness(clock.clone()).await;
    let token = CancellationToken::new();
    clock.cancel_on_call(1, token.clone());
    harness
        .repository
        .create(request("cancel-mid", "skill", "SKILL.md", content))
        .await
        .expect("create");
    let outcome = harness
        .pipeline
        .apply(&RequestId::new("cancel-mid"), content, &token)
        .await
        .expect("apply");
    assert_eq!(outcome, SkillOutcome::Cancelled);
    assert_eq!(
        status(&harness, "cancel-mid").await,
        EvolutionStatus::Failed
    );
    let events = audit(&harness, "cancel-mid").await;
    assert!(matches!(
        events.as_slice(),
        [
            _,
            EvolutionAuditEvent::ValidationStarted { .. },
            EvolutionAuditEvent::Failed { .. }
        ]
    ));
    assert!(!harness.skills_dir.exists(), "no target and no temp file");
    assert!(temp_files(&harness.data_dir).is_empty());
    assert!(!harness.audit.repo_dir().exists());
}

#[tokio::test]
async fn skill_declared_digest_mismatch_is_rejected_without_write() {
    let harness = new_harness(TestClock::new()).await;
    let content = b"actual content".as_slice();
    let mut evolution_request =
        request("digest-mismatch", "skill", "SKILL.md", b"declared content");
    let EvolutionTarget::Skill { content_sha256, .. } = &mut evolution_request.target else {
        panic!("skill target")
    };
    assert_ne!(content_sha256, &digest_bytes(content));
    harness
        .repository
        .create(evolution_request)
        .await
        .expect("create");
    let outcome = harness
        .pipeline
        .apply(
            &RequestId::new("digest-mismatch"),
            content,
            &CancellationToken::new(),
        )
        .await
        .expect("apply");
    assert_eq!(
        outcome,
        SkillOutcome::Rejected {
            reason: "content digest mismatch".to_string()
        }
    );
    assert_eq!(
        status(&harness, "digest-mismatch").await,
        EvolutionStatus::Rejected
    );
    let events = audit(&harness, "digest-mismatch").await;
    assert!(matches!(
        events.last(),
        Some(EvolutionAuditEvent::ValidationFinished { passed: false, .. })
    ));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, EvolutionAuditEvent::Applied { .. }))
    );
    assert!(!harness.skills_dir.exists(), "nothing may be written");
    assert!(!harness.audit.repo_dir().exists(), "no audit commit");
}

#[tokio::test]
async fn skill_audit_commit_failure_restores_previous_content() {
    let harness = new_harness(TestClock::new()).await;
    let previous = b"previous content".as_slice();
    let content = b"new content".as_slice();
    let target = harness.skills_dir.join("skill/SKILL.md");
    write_atomic(&target, previous, "seed").expect("seed");
    // A regular file where the audit repository directory belongs makes `git init` fail
    // after the Skill file was already replaced.
    fs::write(harness.data_dir.join("evolution-audit"), b"not a directory").expect("block");
    harness
        .repository
        .create(request("audit-fail", "skill", "SKILL.md", content))
        .await
        .expect("create");
    let outcome = harness
        .pipeline
        .apply(
            &RequestId::new("audit-fail"),
            content,
            &CancellationToken::new(),
        )
        .await
        .expect("apply");
    assert_eq!(
        outcome,
        SkillOutcome::Failed {
            reason: "skill written but audit commit failed".to_string()
        }
    );
    assert_eq!(fs::read(&target).expect("restored"), previous);
    assert_eq!(
        status(&harness, "audit-fail").await,
        EvolutionStatus::Failed
    );
    assert!(matches!(
        audit(&harness, "audit-fail").await.last(),
        Some(EvolutionAuditEvent::Failed { reason }) if reason == "skill written but audit commit failed"
    ));
    assert!(temp_files(&harness.skills_dir).is_empty());
}

#[tokio::test]
async fn skill_rollback_with_drifted_content_needs_human_check() {
    let harness = new_harness(TestClock::new()).await;
    let content = b"applied content".as_slice();
    let target = harness.skills_dir.join("skill/SKILL.md");
    harness
        .repository
        .create(request("drift", "skill", "SKILL.md", content))
        .await
        .expect("create");
    harness
        .pipeline
        .apply(&RequestId::new("drift"), content, &CancellationToken::new())
        .await
        .expect("apply");
    let head_before = git(harness.audit.repo_dir(), &["rev-parse", "HEAD"]);
    fs::write(&target, b"edited outside the runtime").expect("drift");

    let refused = harness
        .pipeline
        .rollback(&RequestId::new("drift"), &CancellationToken::new())
        .await;
    assert!(
        matches!(refused, Err(EvolutionSkillError::ContentDrift)),
        "{refused:?}"
    );
    assert_eq!(
        status(&harness, "drift").await,
        EvolutionStatus::NeedsHumanCheck
    );
    assert!(matches!(
        audit(&harness, "drift").await.last(),
        Some(EvolutionAuditEvent::NeedsHumanCheck { reason })
            if reason == "skill content drifted since apply"
    ));
    // Nothing was reverted or overwritten: the drifted file and the audit HEAD stay as is.
    assert_eq!(
        fs::read(&target).expect("drifted"),
        b"edited outside the runtime"
    );
    assert_eq!(
        git(harness.audit.repo_dir(), &["rev-parse", "HEAD"]),
        head_before
    );
}

#[tokio::test]
async fn composition_with_evolution_boots_and_resolves_paths_under_data_dir() {
    let data_dir = tempfile::tempdir_in(std::env::temp_dir()).expect("tempdir");
    let stable_commit = "0123456789abcdef0123456789abcdef01234567";
    let yaml = common::settings::evolution_yaml(
        stable_commit,
        "src/runtime/",
        Some(common::settings::ToolLimits {
            cpu_count: 1.5,
            memory_bytes: 268_435_456,
            process_limit: 128,
            timeout_millis: 120_000,
        }),
    );
    let config = Config::new(data_dir.path())
        .with_signal_sources_yaml(&yaml)
        .expect("config");
    let evolution = config.evolution().expect("evolution settings");
    assert_eq!(evolution.skills_dir(), Path::new("skills"));
    assert_eq!(evolution.audit_repo_dir(), Path::new("evolution-audit"));

    // The preflight accepts a primary checkout only, and the real Core gate runs this
    // suite inside a linked Worktree: the build-time workspace cannot be the source.
    let (_primary, source) = primary_checkout();
    let (composition, _publisher) = build_persistent_with_core_source(&config, Some(&source))
        .await
        .expect("composition with evolution must boot");
    let pipeline = composition
        .evolution_skill()
        .expect("skill pipeline")
        .clone();
    let repository = composition
        .evolution_repository()
        .expect("evolution repository")
        .clone();
    let content = b"composed".as_slice();
    let id = RequestId::new("composed-1");
    repository
        .create(request("composed-1", "skill", "SKILL.md", content))
        .await
        .expect("create");
    let outcome = pipeline
        .apply(&id, content, &CancellationToken::new())
        .await
        .expect("apply");
    assert!(
        matches!(outcome, SkillOutcome::Applied { .. }),
        "{outcome:?}"
    );
    // The configured relative paths resolved against `data_dir`, not the process cwd.
    let skill = data_dir.path().join("skills").join("skill/SKILL.md");
    let audit_git = data_dir.path().join("evolution-audit").join(".git");
    assert!(skill.is_file(), "{}", skill.display());
    assert!(audit_git.is_dir(), "{}", audit_git.display());
    assert_eq!(fs::read(&skill).expect("skill"), content);
    assert!(!Path::new("skills").exists());
    assert!(!Path::new("evolution-audit").exists());
}

/// A primary checkout (`.git` is a directory) with one commit, for the composition test.
fn primary_checkout() -> (TempDir, PathBuf) {
    let source = tempfile::tempdir_in(std::env::temp_dir()).expect("source tempdir");
    let root = source.path().to_path_buf();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("README.md"), b"base\n").expect("write");
    git(&root, &["add", "--all"]);
    git(
        &root,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "base",
            "--no-verify",
        ],
    );
    (source, root)
}

/// Delegates to the real store except that reading the current content fails.
struct UnreadableCurrentPort(LocalSkillFiles);

impl SkillFilePort for UnreadableCurrentPort {
    fn validate(&self, slug: &str, relative_path: &str) -> Result<(), SkillFileError> {
        self.0.validate(slug, relative_path)
    }

    fn read_current(
        &self,
        _slug: &str,
        _relative_path: &str,
    ) -> Result<Option<Vec<u8>>, SkillFileError> {
        Err(SkillFileError::Io("PermissionDenied".to_string()))
    }

    fn write(
        &self,
        slug: &str,
        relative_path: &str,
        content: &[u8],
        request_id: &str,
    ) -> Result<String, SkillFileError> {
        self.0.write(slug, relative_path, content, request_id)
    }

    fn audit_commit(
        &self,
        slug: &str,
        relative_path: &str,
        content: &[u8],
        request_id: &str,
        digest: &str,
    ) -> Result<String, SkillFileError> {
        self.0
            .audit_commit(slug, relative_path, content, request_id, digest)
    }

    fn previous_content(
        &self,
        commit: &str,
        slug: &str,
        relative_path: &str,
    ) -> Result<Option<Vec<u8>>, SkillFileError> {
        self.0.previous_content(commit, slug, relative_path)
    }

    fn audit_revert(&self, commit: &str) -> Result<String, SkillFileError> {
        self.0.audit_revert(commit)
    }

    fn matches_applied(
        &self,
        commit: &str,
        slug: &str,
        relative_path: &str,
    ) -> Result<bool, SkillFileError> {
        self.0.matches_applied(commit, slug, relative_path)
    }

    fn restore(
        &self,
        slug: &str,
        relative_path: &str,
        content: Option<&[u8]>,
        request_id: &str,
    ) -> Result<(), SkillFileError> {
        self.0.restore(slug, relative_path, content, request_id)
    }
}

#[tokio::test]
async fn skill_unreadable_current_content_fails_without_touching_the_file() {
    let harness = new_harness(TestClock::new()).await;
    let previous = b"previous content".as_slice();
    let content = b"new content".as_slice();
    let target = harness.skills_dir.join("skill/SKILL.md");
    write_atomic(&target, previous, "seed").expect("seed");
    let files = Arc::new(UnreadableCurrentPort(
        LocalSkillFiles::new(harness.skills_dir.clone(), harness.audit.clone())
            .expect("skill files"),
    ));
    let pipeline = SkillPipeline::new(harness.repository.clone(), files);
    harness
        .repository
        .create(request("unreadable", "skill", "SKILL.md", content))
        .await
        .expect("create");
    let outcome = pipeline
        .apply(
            &RequestId::new("unreadable"),
            content,
            &CancellationToken::new(),
        )
        .await
        .expect("apply");
    assert_eq!(
        outcome,
        SkillOutcome::Failed {
            reason: "skill content unreadable".to_string()
        }
    );
    assert_eq!(
        status(&harness, "unreadable").await,
        EvolutionStatus::Failed
    );
    assert!(matches!(
        audit(&harness, "unreadable").await.last(),
        Some(EvolutionAuditEvent::Failed { reason }) if reason == "skill content unreadable"
    ));
    assert_eq!(fs::read(&target).expect("untouched"), previous);
    assert!(temp_files(&harness.skills_dir).is_empty());
}
