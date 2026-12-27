// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! SQLite watchdog eligibility, page progress and atomic timeout writes.

use octog::adapters::storage::sqlite::open;
use octog::bootstrap::{Composition, Config, build_persistent};
use sqlx::SqlitePool;
use tempfile::TempDir;

async fn fixture() -> (TempDir, Composition, SqlitePool) {
    let dir = TempDir::new().unwrap();
    let (composition, _publisher) = build_persistent(&Config::new(dir.path())).await.unwrap();
    let pool = open(&dir.path().join("octog.db")).await.unwrap();
    (dir, composition, pool)
}

async fn exec(pool: &SqlitePool, sql: &'static str) {
    sqlx::query(sql).execute(pool).await.unwrap();
}

async fn number(pool: &SqlitePool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn seed_page(pool: &SqlitePool) {
    exec(
        pool,
        "WITH RECURSIVE seq(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM seq WHERE i<128)
       INSERT INTO tasks(id,status,created_at,updated_at)
       SELECT printf('t%03d',i),'running',1,1 FROM seq",
    )
    .await;
}

async fn protect_rows(pool: &SqlitePool, blocked: i64) {
    exec(pool, "INSERT INTO sessions(id,created_at) VALUES ('s',1)").await;
    sqlx::query(
        "INSERT INTO attempts(id,task_id,session_id,reason,started_at)
         SELECT id,id,'s','initial',1 FROM tasks ORDER BY id LIMIT ?",
    )
    .bind(blocked)
    .execute(pool)
    .await
    .unwrap();
    exec(
        pool,
        "INSERT INTO operations(id,task_id,attempt_id,status,args_hash,tool_name,created_at)
         SELECT id,task_id,id,CASE WHEN id='t000' THEN 'Executing' ELSE 'Unknown' END,
                'args','tool',1 FROM attempts",
    )
    .await;
}

#[tokio::test]
async fn protected_rows_do_not_block_later_pages_or_publish_events() {
    for blocked in [0_i64, 1, 128] {
        let (_dir, composition, pool) = fixture().await;
        seed_page(&pool).await;
        protect_rows(&pool, blocked).await;
        let watchdog = composition.watchdog().unwrap();
        let expired = watchdog.scan().await.unwrap();
        assert_eq!(expired.len() as i64, 129 - blocked);
        assert_eq!(expired.last().unwrap().task_id.as_str(), "t128");
        assert!(watchdog.scan().await.unwrap().is_empty());
        assert_eq!(
            number(&pool, "SELECT COUNT(*) FROM tasks WHERE status='running'").await,
            blocked
        );
        assert_eq!(
            number(
                &pool,
                "SELECT COUNT(*) FROM tasks JOIN attempts ON tasks.id=attempts.task_id
                 WHERE status='running'"
            )
            .await,
            blocked
        );
        assert_eq!(
            number(
                &pool,
                "SELECT COUNT(*) FROM task_events WHERE kind='task.timeout'"
            )
            .await,
            129 - blocked
        );
        assert_eq!(
            number(
                &pool,
                "SELECT COUNT(*) FROM outbox WHERE topic='task.lifecycle'"
            )
            .await,
            129 - blocked
        );
    }
}

#[tokio::test]
async fn timeout_outbox_conflict_is_not_a_skippable_row() {
    let (_dir, composition, pool) = fixture().await;
    seed_page(&pool).await;
    exec(
        &pool,
        "INSERT INTO outbox(event_id,topic,payload,created_at)
        VALUES ('task-timeout-t000','task.lifecycle','{}',1)",
    )
    .await;
    assert!(matches!(
        composition.watchdog().unwrap().scan().await,
        Err(octog::contracts::errors::StorageError::Conflict { .. })
    ));
    assert_eq!(
        number(&pool, "SELECT COUNT(*) FROM tasks WHERE status='running'").await,
        129
    );
    assert_eq!(number(&pool, "SELECT COUNT(*) FROM task_events").await, 0);
}
