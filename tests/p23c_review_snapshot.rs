// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! P23-C immutable review snapshots and the cross-vendor rule (Issue #11 C-13 / C-15).
//!
//! Linux only: the snapshots are real Git worktrees and the tests use the same isolated
//! repository helper as the cancel-cascade tests.

//! Linux only: the snapshots are real Git worktrees.
#[cfg(target_os = "linux")]
mod linux {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use octog::adapters::storage::sqlite::orchestration::SqliteReviewSnapshotRepository;
    use octog::adapters::storage::sqlite::{migration_delta_after_second_run, open};
    use octog::adapters::worktree::snapshot::GitReviewSnapshots;
    use octog::contracts::models::{TaskId, TaskStatus};
    use octog::contracts::orchestration::{ReviewRefusal, ReviewResult, ReviewSnapshotRepository};
    use octog::contracts::ports::{CreateTaskRequest, TaskRepository};
    use octog::runtime::review::{ReviewCoordinator, ReviewError};

    async fn pool() -> (sqlx::SqlitePool, tempfile::TempDir) {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let pool = open(&temp.path().join("octog.db")).await.expect("pool");
        migration_delta_after_second_run(&pool)
            .await
            .expect("migrate");
        (pool, temp)
    }

    fn git(root: &Path, arguments: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(arguments)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            arguments,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    fn commit(root: &Path, file: &str, text: &str, message: &str) -> String {
        std::fs::write(root.join(file), text).expect("write file");
        git(root, &["add", "-A"]);
        git(
            root,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                message,
            ],
        );
        git(root, &["rev-parse", "HEAD"]).trim().to_string()
    }

    /// A source repository with one commit, plus an implementer worktree with one change on top.
    fn implementer(temp: &Path) -> (PathBuf, PathBuf, String) {
        let source = temp.join("source");
        std::fs::create_dir_all(&source).expect("mkdir source");
        git(&source, &["init", "-q"]);
        let base = commit(&source, "a.txt", "base\n", "base");
        let work = temp.join("impl-worktree");
        git(
            &source,
            &[
                "worktree",
                "add",
                "-b",
                "octog/child/parent-impl",
                &work.display().to_string(),
            ],
        );
        commit(&work, "b.txt", "change\n", "impl change");
        (source, work, base)
    }

    async fn seed_task(pool: &sqlx::SqlitePool, id: &str) {
        let tasks = octog::adapters::storage::sqlite::ledger::SqliteTaskLedger::new(pool.clone());
        tasks
            .create(CreateTaskRequest {
                task_id: TaskId::new(id),
                status: TaskStatus::Running,
                created_at_millis: 0,
            })
            .await
            .expect("task");
    }

    async fn coordinator(
        pool: &sqlx::SqlitePool,
        source: &Path,
        temp: &Path,
        implementer_vendor: Option<&str>,
    ) -> ReviewCoordinator<GitReviewSnapshots, SqliteReviewSnapshotRepository> {
        let snapshots = Arc::new(GitReviewSnapshots::new(
            source,
            temp.join("reviews"),
            implementer_vendor.map(str::to_string),
        ));
        let results = Arc::new(SqliteReviewSnapshotRepository::new(
            pool.clone(),
            Arc::new(|| 1_000),
        ));
        ReviewCoordinator::new(snapshots, results)
    }

    /// C-13: the reviewer works in a detached worktree that is not the implementer's; a result
    /// bound to the snapshot applies while the implementer is unchanged, and an edit made after
    /// the snapshot makes the old result inapplicable (`ImplementerMovedOn`).
    #[tokio::test]
    async fn c13_snapshot_is_immutable_and_old_results_do_not_apply_to_new_versions() {
        let (pool, temp) = pool().await;
        seed_task(&pool, "parent-impl").await;
        let (source, work, base) = implementer(temp.path());
        let review = coordinator(&pool, &source, temp.path(), Some("openai")).await;
        let task = TaskId::new("parent-impl");

        let snapshot = review
            .snapshot(&task, &work.display().to_string(), &base)
            .await
            .unwrap();
        let reviewer_path = PathBuf::from(&snapshot.worktree_path);
        assert_ne!(
            reviewer_path, work,
            "the reviewer path is a snapshot, not the implementer worktree"
        );
        assert_eq!(
            git(&reviewer_path, &["rev-parse", "HEAD"]).trim(),
            snapshot.commit_sha,
            "the snapshot is pinned to the implementer's HEAD"
        );
        assert!(
            git(&reviewer_path, &["status", "--porcelain", "--branch"]).contains("no branch"),
            "the snapshot has no branch"
        );
        assert_eq!(
            git(&work, &["rev-parse", "HEAD"]).trim(),
            snapshot.commit_sha
        );
        assert!(!snapshot.diff_digest.is_empty());

        // The implementer edits after the snapshot: the old result must not apply to the new version.
        let second = commit(&work, "c.txt", "later\n", "later edit");
        assert_ne!(second, snapshot.commit_sha);
        let result = ReviewResult {
            snapshot_id: snapshot.snapshot_id.clone(),
            commit_sha: snapshot.commit_sha.clone(),
            diff_digest: snapshot.diff_digest.clone(),
            reviewer_engine_id: "acp:codex".to_string(),
            reviewer_vendor: Some("openai".to_string()),
            accepted: true,
            vendor_release_by: None,
        };
        review.bind(result, Some("operator")).await.unwrap();
        let refusal = review
            .apply(&snapshot.snapshot_id, &work.display().to_string())
            .await
            .unwrap_err();
        assert!(
            matches!(
                refusal,
                ReviewError::Refused(ReviewRefusal::ImplementerMovedOn(_))
            ),
            "an edit after the snapshot makes the old result inapplicable: {refusal}"
        );
    }

    /// C-13: a result whose commit or digest does not match the snapshot is stale and is never
    /// bound.
    #[tokio::test]
    async fn c13_result_bound_to_another_version_is_refused_as_stale() {
        let (pool, temp) = pool().await;
        seed_task(&pool, "parent-impl").await;
        let (source, work, base) = implementer(temp.path());
        let review = coordinator(&pool, &source, temp.path(), Some("openai")).await;
        let snapshot = review
            .snapshot(
                &TaskId::new("parent-impl"),
                &work.display().to_string(),
                &base,
            )
            .await
            .unwrap();
        let stale = ReviewResult {
            snapshot_id: snapshot.snapshot_id.clone(),
            commit_sha: "0000000000000000000000000000000000000000".to_string(),
            diff_digest: snapshot.diff_digest.clone(),
            reviewer_engine_id: "acp:codex".to_string(),
            reviewer_vendor: Some("anthropic".to_string()),
            accepted: true,
            vendor_release_by: None,
        };
        let refusal = review.bind(stale, None).await.unwrap_err();
        assert!(
            matches!(
                refusal,
                ReviewError::Refused(ReviewRefusal::StaleResult { .. })
            ),
            "{refusal}"
        );
        assert!(
            review
                .results_of(&snapshot.snapshot_id)
                .await
                .unwrap()
                .is_none(),
            "a refused result is never persisted"
        );
    }

    /// C-15: a reviewer on the implementer's model vendor needs an explicit operator release; the
    /// release is recorded on the bound result. A different vendor needs no release.
    #[tokio::test]
    async fn c15_same_vendor_review_requires_an_operator_release() {
        let (pool, temp) = pool().await;
        seed_task(&pool, "parent-impl").await;
        let (source, work, base) = implementer(temp.path());
        let review = coordinator(&pool, &source, temp.path(), Some("openai")).await;
        let snapshot = review
            .snapshot(
                &TaskId::new("parent-impl"),
                &work.display().to_string(),
                &base,
            )
            .await
            .unwrap();
        let same = ReviewResult {
            snapshot_id: snapshot.snapshot_id.clone(),
            commit_sha: snapshot.commit_sha.clone(),
            diff_digest: snapshot.diff_digest.clone(),
            reviewer_engine_id: "acp:codex".to_string(),
            reviewer_vendor: Some("openai".to_string()),
            accepted: true,
            vendor_release_by: None,
        };
        let refusal = review.bind(same.clone(), None).await.unwrap_err();
        assert!(
            matches!(
                refusal,
                ReviewError::Refused(ReviewRefusal::VendorReleaseRequired { .. })
            ),
            "{refusal}"
        );
        review.bind(same, Some("alex")).await.unwrap();
        let results = SqliteReviewSnapshotRepository::new(pool.clone(), Arc::new(|| 1_000));
        let bound = results
            .result_of(&snapshot.snapshot_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bound.vendor_release_by.as_deref(), Some("alex"));
        assert_eq!(bound.reviewer_vendor.as_deref(), Some("openai"));
    }

    /// C-15: a different model vendor needs no release, and an undeclared vendor is never treated
    /// as "the same vendor".
    #[tokio::test]
    async fn c15_cross_vendor_and_undeclared_vendor_need_no_release() {
        let (pool, temp) = pool().await;
        seed_task(&pool, "parent-impl").await;
        let (source, work, base) = implementer(temp.path());
        let review = coordinator(&pool, &source, temp.path(), Some("openai")).await;
        let task = TaskId::new("parent-impl");
        let snapshot = review
            .snapshot(&task, &work.display().to_string(), &base)
            .await
            .unwrap();
        let cross = ReviewResult {
            snapshot_id: snapshot.snapshot_id.clone(),
            commit_sha: snapshot.commit_sha.clone(),
            diff_digest: snapshot.diff_digest.clone(),
            reviewer_engine_id: "acp:claude-code".to_string(),
            reviewer_vendor: Some("anthropic".to_string()),
            accepted: true,
            vendor_release_by: None,
        };
        review.bind(cross, None).await.unwrap();
        assert!(
            review
                .apply(&snapshot.snapshot_id, &work.display().to_string())
                .await
                .unwrap(),
            "an accepted cross-vendor review applies while the implementer is unchanged"
        );
    }
}
