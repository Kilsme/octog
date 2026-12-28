// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Upgrade coverage for databases that applied the released migrations before the domain rename.

use octog::adapters::storage::sqlite::{migration_delta_after_second_run, open};
use sha2::{Digest, Sha384};

const APPLIED_MIGRATIONS: [(i64, &str, &str); 13] = [
    (1, "initial", include_str!("../migrations/0001_initial.sql")),
    (
        2,
        "ledger bindings",
        include_str!("../migrations/0002_ledger_bindings.sql"),
    ),
    (
        3,
        "attempt ledger",
        include_str!("../migrations/0003_attempt_ledger.sql"),
    ),
    (
        4,
        "memory fts",
        include_str!("../migrations/0004_memory_fts.sql"),
    ),
    (
        5,
        "task created at",
        include_str!("../migrations/0005_task_created_at.sql"),
    ),
    (
        6,
        "operation reviews",
        include_str!("../migrations/0006_operation_reviews.sql"),
    ),
    (
        7,
        "retention orchestration",
        include_str!("../migrations/0007_retention_orchestration.sql"),
    ),
    (
        8,
        "retention audit cursor tokens",
        include_str!("../migrations/0008_retention_audit_cursor_tokens.sql"),
    ),
    (
        9,
        "sandbox ticket binding",
        include_str!("../migrations/0009_sandbox_ticket_binding.sql"),
    ),
    (
        10,
        "signal ingestion",
        include_str!("../migrations/0010_signal_ingestion.sql"),
    ),
    (
        11,
        "notice ledger",
        include_str!("../migrations/0011_notice_ledger.sql"),
    ),
    (
        12,
        "notice ledger audit",
        include_str!("../migrations/0012_notice_ledger_audit.sql"),
    ),
    (
        13,
        "evolution ledger",
        include_str!("../migrations/0013_evolution_ledger.sql"),
    ),
];

#[tokio::test]
async fn released_v13_database_upgrades_without_losing_rows_or_constraints() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let pool = open(&directory.path().join("octog.db"))
        .await
        .expect("open legacy database");
    sqlx::query(
        "CREATE TABLE _sqlx_migrations (
            version BIGINT PRIMARY KEY,
            description TEXT NOT NULL,
            installed_on TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
            success BOOLEAN NOT NULL,
            checksum BLOB NOT NULL,
            execution_time BIGINT NOT NULL
        )",
    )
    .execute(&pool)
    .await
    .expect("migration history table");
    // Compare the released prefix only. Newer migrations must still run during upgrade.
    let embedded = sqlx::migrate!("./migrations");
    let released: Vec<_> = embedded
        .iter()
        .filter(|migration| migration.version <= 13)
        .collect();
    assert_eq!(released.len(), APPLIED_MIGRATIONS.len());
    for ((version, description, source), migration) in APPLIED_MIGRATIONS.into_iter().zip(released)
    {
        let checksum = Sha384::digest(source.as_bytes()).to_vec();
        assert_eq!(migration.version, version);
        assert_eq!(
            migration.description.as_ref(),
            description,
            "migration {version}"
        );
        assert_eq!(
            migration.checksum.as_ref(),
            checksum.as_slice(),
            "migration {version}"
        );
        sqlx::raw_sql(source)
            .execute(&pool)
            .await
            .expect("apply released schema");
        sqlx::query(
            "INSERT INTO _sqlx_migrations
                (version, description, success, checksum, execution_time)
             VALUES (?, ?, TRUE, ?, 0)",
        )
        .bind(version)
        .bind(description)
        .bind(checksum)
        .execute(&pool)
        .await
        .expect("released migration history");
    }
    sqlx::query(
        "INSERT INTO tasks(id, status, created_at, updated_at) VALUES ('legacy-task', 'running', 8, 12)",
    )
    .execute(&pool)
    .await
    .expect("legacy task");
    sqlx::query(
        "INSERT INTO external_signals
            (source_id, key, content_digest, headline, observed_at_millis, token_class)
         VALUES ('feed', 'signal', zeroblob(32), 'legacy signal', 10, 'zero')",
    )
    .execute(&pool)
    .await
    .expect("legacy signal");
    sqlx::query(
        "INSERT INTO notice_topics
            (topic_id, source_id, urgency, salience, ignore_count, last_notice_at_millis,
             updated_at_millis)
         VALUES ('topic', 'feed', 'normal', 61, 2, NULL, 20);
         INSERT INTO notice_intents
            (intent_id, topic_id, urgency, dedupe_key, headline, state, reason,
             deliver_after_millis, created_at_millis, updated_at_millis)
         VALUES ('intent', 'topic', 'normal', 'dedupe', 'notice', 'inbox', 'threshold', NULL, 20, 20)",
    )
    .execute(&pool)
    .await
    .expect("legacy notice rows");
    sqlx::query(
        "INSERT INTO evolution_requests
            (request_id, tier, status, target_kind, target_payload, stable_commit,
             authorization_ref, created_at_millis, updated_at_millis)
         VALUES
            ('core', 'L3', 'Requested', 'patch', '{}', NULL, 'approval', 30, 30),
            ('skill', 'L1', 'Requested', 'skill', 'skill', NULL, 'approval', 30, 30),
            ('tool', 'L2', 'Requested', 'tool', 'tool', NULL, 'approval', 30, 30);
         INSERT INTO evolution_audit (id, request_id, event, payload, at_millis)
         VALUES (41, 'skill', 'Created', '{}', 30)",
    )
    .execute(&pool)
    .await
    .expect("legacy evolution rows");
    sqlx::query(
        "INSERT INTO resource_locks (key, owner_task_id, expires_at)
         VALUES ('shared', 'legacy-a', 999999), ('shared', 'legacy-b', 999999)",
    )
    .execute(&pool)
    .await
    .expect("ambiguous legacy lock owners");

    assert_eq!(
        migration_delta_after_second_run(&pool)
            .await
            .expect("upgrade released database"),
        0
    );

    let task: (String, i64, i64) =
        sqlx::query_as("SELECT status, created_at, updated_at FROM tasks WHERE id='legacy-task'")
            .fetch_one(&pool)
            .await
            .expect("preserved task");
    assert_eq!(task, ("running".to_string(), 8, 12));
    let signal: (String, String, i64) =
        sqlx::query_as("SELECT headline, cost_class, length(content_digest) FROM external_signals")
            .fetch_one(&pool)
            .await
            .expect("upgraded signal");
    assert_eq!(
        signal,
        ("legacy signal".to_string(), "free".to_string(), 32)
    );
    let notice: (i64, i64, String) = sqlx::query_as(
        "SELECT priority_score, dismiss_count,
            (SELECT urgency FROM notice_intents WHERE topic_id = notice_topics.topic_id)
         FROM notice_topics",
    )
    .fetch_one(&pool)
    .await
    .expect("upgraded notice");
    assert_eq!(notice, (61, 2, "normal".to_string()));
    let tiers: Vec<(String, String)> =
        sqlx::query_as("SELECT request_id, tier FROM evolution_requests ORDER BY request_id")
            .fetch_all(&pool)
            .await
            .expect("upgraded tiers");
    assert_eq!(
        tiers,
        [
            ("core".to_string(), "Core".to_string()),
            ("skill".to_string(), "Skill".to_string()),
            ("tool".to_string(), "Tool".to_string()),
        ]
    );
    let audit: (i64, String) =
        sqlx::query_as("SELECT id, request_id FROM evolution_audit WHERE id = 41")
            .fetch_one(&pool)
            .await
            .expect("preserved audit row");
    assert_eq!(audit, (41, "skill".to_string()));
    let legacy_locks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM resource_locks")
        .fetch_one(&pool)
        .await
        .expect("legacy locks are invalidated");
    assert_eq!(legacy_locks, 0);
    sqlx::query(
        "INSERT INTO resource_locks (key, owner_task_id, owner_attempt_id, expires_at)
         VALUES ('shared', 'task', 'attempt-a', 999999)",
    )
    .execute(&pool)
    .await
    .expect("first Attempt owner");
    sqlx::query(
        "INSERT INTO resource_locks (key, owner_task_id, owner_attempt_id, expires_at)
         VALUES ('shared', 'task', 'attempt-b', 999999)",
    )
    .execute(&pool)
    .await
    .expect_err("one resource has only one owner row");
    let foreign_key_violations = sqlx::query("PRAGMA foreign_key_check")
        .fetch_all(&pool)
        .await
        .expect("foreign key check");
    assert!(foreign_key_violations.is_empty());

    sqlx::query(
        "INSERT INTO evolution_audit (request_id, event, payload, at_millis)
         VALUES ('skill', 'PostUpgrade', '{}', 40)",
    )
    .execute(&pool)
    .await
    .expect("audit sequence survives the rebuild");
    let next_audit_id: i64 = sqlx::query_scalar("SELECT MAX(id) FROM evolution_audit")
        .fetch_one(&pool)
        .await
        .expect("next audit id");
    assert_eq!(next_audit_id, 42);
    let append_only_error = sqlx::query("UPDATE evolution_audit SET payload = '{}' WHERE id = 41")
        .execute(&pool)
        .await
        .expect_err("audit trigger survives the rebuild");
    assert!(append_only_error.to_string().contains("append-only"));
    sqlx::query(
        "INSERT INTO external_signals
            (source_id, key, content_digest, headline, observed_at_millis, cost_class)
         VALUES ('feed', 'invalid', zeroblob(32), 'invalid', 40, 'zero')",
    )
    .execute(&pool)
    .await
    .expect_err("legacy signal cost is rejected");
    sqlx::query(
        "INSERT INTO evolution_requests
            (request_id, tier, status, target_kind, target_payload, authorization_ref,
             created_at_millis, updated_at_millis)
         VALUES ('legacy', 'L1', 'Requested', 'skill', 'skill', 'approval', 40, 40)",
    )
    .execute(&pool)
    .await
    .expect_err("legacy tier is rejected");
}

async fn database_at_version(dir: &std::path::Path, version: i64) -> sqlx::SqlitePool {
    let old = tempfile::TempDir::new().unwrap();
    let upper_bound = format!("{:04}", version + 1);
    for entry in std::fs::read_dir("migrations").unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let filename = name.to_str().unwrap();
        if filename.ends_with(".sql") && filename < upper_bound.as_str() {
            std::fs::copy(entry.path(), old.path().join(&name)).unwrap();
        }
    }
    let pool = open(&dir.join("octog.db")).await.unwrap();
    sqlx::migrate::Migrator::new(old.path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT MAX(version) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap(),
        version
    );
    pool
}

#[tokio::test]
async fn permission_denials_preserve_v22_operations_and_reject_conflicting_replays() {
    use octog::adapters::storage::sqlite::ledger::SqliteOperationLedger;
    use octog::contracts::errors::StorageError;
    use octog::contracts::ports::{
        DenialExit, DenialSource, PermissionDenial, ToolOperationLedger,
    };

    let dir = tempfile::tempdir().unwrap();
    let pool = database_at_version(dir.path(), 22).await;
    sqlx::query("INSERT INTO tasks(id, status, updated_at) VALUES ('old', 'running', 1)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO sessions(id, created_at) VALUES ('session', 1)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO attempts(id, task_id, session_id, reason, started_at)
                 VALUES ('attempt', 'old', 'session', 'initial', 1)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO operations(id, task_id, attempt_id, status, args_hash, created_at)
                 VALUES ('op', 'old', 'attempt', 'Unknown', 'original', 1)",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(migration_delta_after_second_run(&pool).await.unwrap(), 0);
    assert_eq!(
        sqlx::query_as::<_, (String, String)>(
            "SELECT status, args_hash FROM operations WHERE id = 'op'"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        ("Unknown".into(), "original".into())
    );
    let ledger = SqliteOperationLedger::new(pool.clone());
    let attempt = PermissionDenial {
        source: DenialSource::Probe,
        scope_hash: "a".repeat(64),
        session_hash: "b".repeat(64),
        call_hash: None,
        tool_hash: "c".repeat(64),
        input_hash: "d".repeat(64),
        exit: DenialExit::ProbeStarted,
        timestamp_millis: 1,
    };
    let terminal = PermissionDenial {
        call_hash: Some("e".repeat(64)),
        exit: DenialExit::DeniedByPep,
        timestamp_millis: 2,
        ..attempt.clone()
    };
    assert!(
        ledger
            .append_permission_denial(terminal.clone())
            .await
            .is_err()
    );
    ledger
        .append_permission_denial(attempt.clone())
        .await
        .unwrap();
    let unrelated = PermissionDenial {
        input_hash: "f".repeat(64),
        exit: DenialExit::NotAttempted,
        ..attempt.clone()
    };
    assert!(ledger.append_permission_denial(unrelated).await.is_err());
    ledger
        .append_permission_denial(terminal.clone())
        .await
        .unwrap();
    let mut replay = terminal.clone();
    replay.timestamp_millis = 3;
    ledger
        .append_permission_denial(replay.clone())
        .await
        .unwrap();
    replay.input_hash = "f".repeat(64);
    assert!(matches!(
        ledger.append_permission_denial(replay).await,
        Err(StorageError::Conflict { .. })
    ));
    let missing = PermissionDenial {
        exit: DenialExit::NotAttempted,
        ..attempt
    };
    assert!(ledger.append_permission_denial(missing).await.is_err());
    for statement in [
        "UPDATE permission_denials SET input_hash = tool_hash",
        "DELETE FROM permission_denials",
        "INSERT INTO permission_denials SELECT * FROM permission_denials",
        "INSERT OR REPLACE INTO permission_denials
         SELECT source, scope_hash, session_hash, call_hash, tool_hash, tool_hash, exit_class, created_at
         FROM permission_denials",
    ] {
        assert!(sqlx::query(statement).execute(&pool).await.is_err());
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM permission_denials")
            .fetch_one(&pool)
            .await
            .unwrap(),
        2
    );
}

#[tokio::test]
async fn a_failed_denial_migration_rolls_back_its_schema_and_version() {
    let dir = tempfile::tempdir().unwrap();
    let pool = database_at_version(dir.path(), 22).await;
    // A collision after CREATE TABLE must not leave a partial upgrade.
    sqlx::query("CREATE INDEX idx_denial_probe_exit ON operations(created_at)")
        .execute(&pool)
        .await
        .unwrap();
    assert!(migration_delta_after_second_run(&pool).await.is_err());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT MAX(version) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap(),
        22
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM sqlite_schema WHERE name='permission_denials'"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        0
    );
    sqlx::query("DROP INDEX idx_denial_probe_exit")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(migration_delta_after_second_run(&pool).await.unwrap(), 0);
}

#[tokio::test]
async fn monitoring_indexes_preserve_attempt_ownership_on_a_v21_upgrade() {
    let dir = tempfile::TempDir::new().unwrap();
    let pool = database_at_version(dir.path(), 21).await;
    sqlx::query(
        "INSERT INTO resource_locks (key,owner_task_id,owner_attempt_id,expires_at)
         VALUES ('workspace','task','attempt',123456)",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(migration_delta_after_second_run(&pool).await.unwrap(), 0);
    let lease: (String, String, i64) = sqlx::query_as(
        "SELECT owner_task_id,owner_attempt_id,expires_at FROM resource_locks WHERE key='workspace'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(lease, ("task".into(), "attempt".into(), 123456));
    let indexes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sqlite_schema WHERE type='index' AND tbl_name='tasks'
         AND name IN ('idx_tasks_status_time','idx_tasks_running_creation')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(indexes, 2);
}

// Model the persisted task shape written by the old orchestrator without
// relying on the new runtime to remain able to write an oversized ID.
#[tokio::test]
async fn legacy_child_survives_upgrade_and_reopen() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("octog.db");
    let pool = database_at_version(dir.path(), 20).await;
    let child = format!("parent-{}", "x".repeat(249));
    sqlx::query("INSERT INTO tasks(id,status,created_at,updated_at) VALUES ('parent','running',1,1),(?,'queued',1,1)").bind(&child).execute(&pool).await.unwrap();
    pool.close().await;
    let config = octog::bootstrap::Config::new(dir.path());
    for _ in 0..2 {
        octog::bootstrap::build_persistent(&config)
            .await
            .expect("legacy database reopens");
        let pool = open(&db).await.unwrap();
        let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM tasks ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(ids, ["parent", child.as_str()]);
        pool.close().await;
    }
}
