// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! The ledger surface: `operations.args_hash` is the SHA-256 over Canonical JSON of the call
//! arguments, and nothing persisted under the data directory keeps the raw arguments.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use octog::adapters::storage::sqlite;
use octog::adapters::storage::sqlite::ledger::{SqliteOperationLedger, SqliteTaskLedger};
use octog::contracts::errors::PermissionError;
use octog::contracts::models::{AttemptId, SessionId, TaskId, TaskStatus, Track};
use octog::contracts::permissions::{PermissionDecision, PermissionRequest};
use octog::contracts::ports::{
    CreateTaskRequest, PermissionHandler, TaskRepository, ToolCallOutcome, ToolCallRequest,
    ToolExecutor,
};
use octog::kernel::policy_scope::{ToolExecutionScope, with_tool_scope};
use octog::runtime::tool_ledger::LedgerBoundToolExecutor;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::support::{
    SECRETS, assert_no_canary, assert_no_secret, canonical_json, expected_args_hash, find_secret,
    secret, sha256_hex,
};

/// A permission handler that allows every call; the ledger is what is under test.
struct AllowEverything;

#[async_trait]
impl PermissionHandler for AllowEverything {
    async fn decide(
        &self,
        _request: &PermissionRequest,
    ) -> Result<PermissionDecision, PermissionError> {
        Ok(PermissionDecision::AllowOnce)
    }
}

/// The tool the governed executor calls. It answers without looking at the arguments, so a
/// secret in the arguments can reach the database only through the ledger itself.
struct FixedAnswer;

#[async_trait]
impl ToolExecutor for FixedAnswer {
    async fn execute(
        &self,
        _request: &ToolCallRequest,
    ) -> Result<ToolCallOutcome, octog::contracts::errors::ToolError> {
        Ok(ToolCallOutcome {
            ok: true,
            output_json: r#"{"answer":"ok"}"#.to_string(),
        })
    }
}

struct LedgerRoot {
    _directory: tempfile::TempDir,
    pool: sqlx::SqlitePool,
}

/// A migrated ledger in a temporary root, with the Running Task and Attempt a call needs.
async fn ledger_root() -> LedgerRoot {
    let directory = tempfile::TempDir::new().expect("temporary directory");
    let database = directory.path().join("octog.db");
    let pool = sqlite::open(&database).await.expect("open the ledger");
    sqlite::migration_delta_after_second_run(&pool)
        .await
        .expect("run the migrations");
    SqliteTaskLedger::new(pool.clone())
        .create(CreateTaskRequest {
            task_id: TaskId::new("task-1"),
            status: TaskStatus::Running,
            created_at_millis: 0,
        })
        .await
        .expect("seed the task");
    sqlx::query("INSERT INTO sessions (id, created_at) VALUES ('session-a1', 0)")
        .execute(&pool)
        .await
        .expect("seed the session");
    sqlx::query(
        "INSERT INTO attempts (id, task_id, session_id, reason, started_at)
         VALUES ('a1', 'task-1', 'session-a1', 'test', 0)",
    )
    .execute(&pool)
    .await
    .expect("seed the attempt");
    LedgerRoot {
        _directory: directory,
        pool,
    }
}

/// One tool call through the governed executor over the real SQLite ledger.
async fn call(
    root: &LedgerRoot,
    arguments_json: &str,
) -> Result<ToolCallOutcome, octog::contracts::errors::ToolError> {
    static TICK: AtomicU64 = AtomicU64::new(1);
    let executor = LedgerBoundToolExecutor::new(
        Arc::new(AllowEverything),
        Arc::new(SqliteOperationLedger::new(root.pool.clone())),
        Arc::new(FixedAnswer),
    )
    // A strictly increasing clock, so the rows are stored and read back in call order.
    .with_clock(Arc::new(|| TICK.fetch_add(1, Ordering::SeqCst)));
    let scope = Arc::new(ToolExecutionScope::new(
        TaskId::new("task-1"),
        AttemptId::new("a1"),
        SessionId::new("session-a1".to_string()),
        Track::Task,
        ".".to_string(),
        "snap".to_string(),
        None,
        CancellationToken::new(),
    ));
    with_tool_scope(
        scope,
        executor.execute(&ToolCallRequest {
            call_id: "call-1".to_string(),
            normalized_name: "sys_session_get_info".to_string(),
            arguments_json: arguments_json.to_string(),
        }),
    )
    .await
}

async fn operation_rows(root: &LedgerRoot) -> Vec<(String, String, Option<String>)> {
    sqlx::query_as::<_, (String, String, Option<String>)>(
        // `rowid` is the insertion order; the test clock and the ids do not order the rows.
        "SELECT args_hash, status, result FROM operations ORDER BY rowid",
    )
    .fetch_all(&root.pool)
    .await
    .expect("read the operations")
}

/// Every text value of every column of every table, read through SQL.
async fn persisted_text(root: &LedgerRoot) -> String {
    let tables = sqlx::query_scalar::<_, String>(
        "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name",
    )
    .fetch_all(&root.pool)
    .await
    .expect("list the tables");
    let mut bytes = Vec::new();
    for table in &tables {
        // Identifiers cannot be bound as parameters, so they are interpolated only after the
        // check below proved that each name is a plain SQL identifier.
        assert!(
            !table.is_empty()
                && table
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
            "unexpected table name"
        );
        // The name was validated above, so the statement cannot be changed by it.
        let columns = sqlx::query_as::<_, (i64, String)>(sqlx::AssertSqlSafe(format!(
            "PRAGMA table_info(\"{table}\")"
        )))
        .fetch_all(&root.pool)
        .await
        .expect("list the columns");
        for (_, column) in columns {
            assert!(
                !column.is_empty()
                    && column
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
                "unexpected column name in {table}"
            );
            let values = sqlx::query_scalar::<_, Vec<u8>>(sqlx::AssertSqlSafe(format!(
                "SELECT COALESCE(CAST(\"{column}\" AS BLOB), X'') FROM \"{table}\""
            )))
            .fetch_all(&root.pool)
            .await
            .expect("read the column");
            bytes.extend(values.into_iter().flatten());
        }
    }
    String::from_utf8_lossy(&bytes).to_string()
}

/// Every byte of every file under the temporary root, including the write-ahead log.
fn persisted_bytes(root: &LedgerRoot) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    fn collect(directory: &std::path::Path, files: &mut Vec<(std::path::PathBuf, Vec<u8>)>) {
        for entry in std::fs::read_dir(directory).expect("read the directory") {
            let path = entry.expect("directory entry").path();
            if path.is_dir() {
                collect(&path, files);
            } else {
                files.push((
                    path.clone(),
                    std::fs::read(&path).expect("read the persisted file"),
                ));
            }
        }
    }
    let mut files = Vec::new();
    collect(root._directory.path(), &mut files);
    files
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    needle.len() <= haystack.len() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// Fail-closed: no synthetic secret and no fixture fragment is stored anywhere under the
/// data directory, neither as decoded text nor as raw file bytes.
fn assert_nothing_persisted(root: &LedgerRoot, text: &str) {
    assert_no_secret(text, "the ledger");
    assert_no_canary(text, "the ledger");
    for (path, bytes) in persisted_bytes(root) {
        for fixture in SECRETS {
            assert!(
                !contains(&bytes, fixture.value.as_bytes()),
                "the ledger keeps the raw {} in {}",
                fixture.kind,
                path.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("?")
            );
        }
        assert!(
            !contains(&bytes, super::support::CANARY.as_bytes()),
            "the ledger keeps fixture material in {:?}",
            path.file_name()
        );
    }
}

/// Golden vectors, produced independently of the product encoder (`src/kernel/json_digest.rs`)
/// and of the test oracle (`support::canonical_json`). The first four inputs have a canonical form
/// written by hand and a digest from `sha256sum`. The last five have a canonical form and a digest
/// from Python `json.dumps(sort_keys=True)` and `hashlib.sha256`, so that an encoder and an oracle
/// that share the same mistake still fail here.
const GOLDEN: &[(&str, &str, &str)] = &[
    (
        "{}",
        "{}",
        "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a",
    ),
    (
        r#"{"b":1,"a":null}"#,
        r#"{"a":null,"b":1}"#,
        "c0bf82ad036cb0a5a03d6759c1b7b8b1f70a39b32dd96ed3977c7f2831ee3b56",
    ),
    (
        r#"{"a":false,"b":0,"c":"","d":[],"e":{}}"#,
        r#"{"a":false,"b":0,"c":"","d":[],"e":{}}"#,
        "5e649a007b295256c0ef6e0aae09c313e54a8ba1d2862b0ad48084ae93ef1f00",
    ),
    (
        r#"{"cmd":"echo é SYNTH ok","nested":{"z":[1,2],"a":{}}}"#,
        "{\"cmd\":\"echo é SYNTH ok\",\"nested\":{\"a\":{},\"z\":[1,2]}}",
        "181f30e8e0db1d4ef8e76c8ac252e5c31cfa13b231384b1d1ed4df0d6fc171ae",
    ),
    // Escapes: quotes, backslashes, an unescaped slash, control characters and DEL.
    // Key order: UTF-8 bytes, so an upper-case ASCII key comes before a lower-case one and
    // before a non-ASCII key; a locale or case-insensitive order gives another form.
    (
        "{\"text\":\"quote \\\" backslash \\\\ slash / line\\n tab\\t cr\\r bs\\b ff\\f ctrl\\u0001\\u001f del\\u007f\",\"order\":{\"z\":1,\"é\":2,\"😀\":3,\"Ä\":4,\"a\":5,\"B\":6}}",
        "{\"order\":{\"B\":6,\"a\":5,\"z\":1,\"Ä\":4,\"é\":2,\"😀\":3},\"text\":\"quote \\\" backslash \\\\ slash / line\\n tab\\t cr\\r bs\\b ff\\f ctrl\\u0001\\u001f del\u{7f}\"}",
        "179ea07c3981aa4041d6d3b7d830b660c6f4700c8323d381a44a857d84b3755e",
    ),
    (
        "{\"floats\":[1.5,-0.25,0.1,0.0,-0.0],\"integers\":[9007199254740993,-9007199254740993,0]}",
        "{\"floats\":[1.5,-0.25,0.1,0.0,-0.0],\"integers\":[9007199254740993,-9007199254740993,0]}",
        "d2ffd5849615e829512dbd823cddda6b1fe4b43ff20478dd00a633269d8d68e5",
    ),
    (
        "[\"é\",\"😀\",\"Ä\",\"a\"]",
        "[\"é\",\"😀\",\"Ä\",\"a\"]",
        "67d1809f06dc02c4711ae22ed134140b9dde6ed2bfd5073bfd80d52447b26dec",
    ),
    // Key order: byte order, so upper-case ASCII comes before lower-case ASCII. A
    // case-insensitive order gives another form.
    (
        "{\"B\":1,\"a\":2,\"b\":3,\"A\":4,\"Z\":5,\"z\":6}",
        "{\"A\":4,\"B\":1,\"Z\":5,\"a\":2,\"b\":3,\"z\":6}",
        "e00ac9d94f2a653d6dd62b5616b48b06a36a2c4d01e9e10c897a0d27f92e021f",
    ),
    // A float keeps its form: `0.0` and `-0.0` are not the integer `0`.
    (
        "{\"count\":0,\"negative\":-0.0,\"positive\":0.0}",
        "{\"count\":0,\"negative\":-0.0,\"positive\":0.0}",
        "956252acac08848ef5a6922b4cc90aa9a9717b245034ca3b29ac87d62c492a92",
    ),
];

#[test]
fn the_digest_oracle_matches_golden_vectors() {
    for (raw, canonical, digest) in GOLDEN {
        let arguments: Value = serde_json::from_str(raw).expect("golden input");
        assert_eq!(
            canonical_json(&arguments),
            *canonical,
            "canonical form of {raw}"
        );
        assert_eq!(sha256_hex(canonical.as_bytes()), *digest, "digest of {raw}");
        assert_eq!(expected_args_hash(&arguments), *digest, "oracle of {raw}");
    }
}

/// The product encoder (`src/kernel/json_digest.rs`) and the ledger agree with the golden
/// vectors. The oracle above is written for these tests; this test sends the same inputs
/// through the product: once to the encoder itself and once through the ledger, which persists
/// the digest.
#[tokio::test]
async fn the_product_digest_matches_the_golden_vectors() {
    use octog::kernel::json_digest;

    let root = ledger_root().await;
    for (raw, canonical, digest) in GOLDEN {
        let arguments: Value = serde_json::from_str(raw).expect("golden input");
        assert_eq!(
            json_digest::canonical_json(&arguments),
            *canonical,
            "the product encoder writes the canonical form of {raw}"
        );
        assert_eq!(
            json_digest::canonical_sha256(&arguments),
            *digest,
            "the product encoder digests {raw}"
        );

        call(&root, raw)
            .await
            .unwrap_or_else(|error| panic!("`{raw}` must be ledgered: {error}"));
        let rows = operation_rows(&root).await;
        let persisted = rows.last().expect("one row per call").0.as_str();
        assert_eq!(
            persisted, *digest,
            "the ledger digests `{raw}` as the vector"
        );
    }
}

/// A-01: a call without sensitive material is ledgered with the digest of its arguments and
/// the result of the tool, and nothing else.
#[tokio::test]
async fn a01_arguments_without_sensitive_material_are_ledgered_as_a_digest() {
    let root = ledger_root().await;

    let outcome = call(&root, r#"{"request":"status"}"#)
        .await
        .expect("the call succeeds");

    assert!(outcome.ok);
    let rows = operation_rows(&root).await;
    assert_eq!(rows.len(), 1, "exactly one operation is ledgered");
    assert_eq!(rows[0].1, "Succeeded");
    assert_eq!(rows[0].0, expected_args_hash(&json!({"request": "status"})));
    assert_eq!(rows[0].2.as_deref(), Some("{\"answer\":\"ok\"}"));
    assert_eq!(
        rows[0].0, "3f79b8373a87158d82daea147d38ab2e91b4dd39ba451b0e67ed615f3fad4b59",
        "the digest is taken from the canonical form, not from the wire order"
    );
}

/// Fail-closed: the arguments carry credentials, a URL credential, private paths and raw
/// transcript material. The ledger keeps their digest only.
#[tokio::test]
async fn arguments_with_sensitive_material_are_never_persisted_raw() {
    let root = ledger_root().await;
    let arguments = json!({
        "api_key": secret("key assignment"),
        "authorization": secret("bearer token"),
        "registry": secret("URL credential"),
        "unix_key": secret("Unix private path"),
        "windows_key": secret("Windows private path"),
        "transcript": secret("raw transcript"),
    });

    call(&root, &arguments.to_string())
        .await
        .expect("the call succeeds");

    let rows = operation_rows(&root).await;
    assert_eq!(rows.len(), 1, "exactly one operation is ledgered");
    assert_eq!(rows[0].1, "Succeeded");
    assert_eq!(
        rows[0].0,
        expected_args_hash(&arguments),
        "args_hash is the digest over the canonical arguments"
    );
    let text = persisted_text(&root).await;
    assert_nothing_persisted(&root, &text);
}

/// Fail-closed: the digest does not depend on the order of the keys on the wire, and two
/// different arguments never share one digest.
#[tokio::test]
async fn digest_is_canonical_and_distinguishes_different_arguments() {
    let root = ledger_root().await;
    call(&root, r#"{"api_key":"one","b":2}"#)
        .await
        .expect("first call");
    call(&root, r#"{"b":2,"api_key":"one"}"#)
        .await
        .expect("second call");
    call(&root, r#"{"api_key":"two","b":2}"#)
        .await
        .expect("third call");

    let rows = operation_rows(&root).await;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].0, rows[1].0, "key order does not change the digest");
    assert_ne!(
        rows[2].0, rows[0].0,
        "a different value has a different digest"
    );
    assert_nothing_persisted(&root, &persisted_text(&root).await);
}

/// A-02 and A-03: empty, null, default, zero and false values, one-field and deep nesting, and
/// a very long value. None of them panics, and none is taken for sensitive material.
#[tokio::test]
async fn a02_a03_boundary_arguments_are_hashed_without_panic_or_false_positive() {
    let root = ledger_root().await;
    let deep = (0..90).fold(
        json!("leaf"),
        |inner, index| json!({ "n": inner, "i": index }),
    );
    let cases: Vec<(&str, Value)> = vec![
        ("empty string", json!("")),
        ("empty array", json!([])),
        ("empty object", json!({})),
        ("one field", json!({ "field": "value" })),
        (
            "empty nested arrays and objects",
            json!({ "a": [[], {}], "b": [{ "c": [] }] }),
        ),
        (
            "many fields",
            Value::Object(
                (0..500)
                    .map(|index| (format!("key-{index:04}"), json!(index)))
                    .collect::<serde_json::Map<String, Value>>(),
            ),
        ),
        ("deep nesting", json!({ "deep": deep })),
        ("very long value", json!({ "text": "x".repeat(256 * 1024) })),
        ("null field", json!({ "value": null })),
        ("optional field absent", json!({ "command": "ls" })),
        (
            "explicit default",
            json!({ "command": "", "timeout": 0, "recursive": false }),
        ),
        // `-0` alone is the integer `0`; the float negative zero is `-0.0`.
        ("zero", json!({ "count": 0, "negative": -0.0 })),
        ("false", json!({ "flag": false })),
        ("empty string field", json!({ "name": "" })),
    ];

    for (label, arguments) in &cases {
        let before = operation_rows(&root).await.len();
        call(&root, &arguments.to_string())
            .await
            .unwrap_or_else(|error| panic!("`{label}` must be ledgered: {error}"));
        let rows = operation_rows(&root).await;
        assert_eq!(rows.len(), before + 1, "`{label}` adds one operation");
        let row = &rows[before];
        assert_eq!(row.1, "Succeeded", "`{label}`");
        assert_eq!(
            row.0.len(),
            64,
            "`{label}`: args_hash is a SHA-256 hex digest"
        );
        assert!(row.0.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(row.0, expected_args_hash(arguments), "`{label}`");
    }

    // Empty, null, zero and false are different inputs: each keeps its own digest.
    let rows = operation_rows(&root).await;
    let digests: Vec<&String> = rows.iter().map(|row| &row.0).collect();
    let unique: std::collections::BTreeSet<&String> = digests.iter().copied().collect();
    assert_eq!(
        unique.len(),
        digests.len(),
        "no two boundary inputs share a digest"
    );
    let text = persisted_text(&root).await;
    assert_no_secret(&text, "the ledger");
    assert!(!text.contains("leaf"), "the nested value is not stored");
}

/// Fail-closed: arguments that are not valid JSON are hashed as the raw string; the string
/// itself is never stored.
#[tokio::test]
async fn arguments_that_are_not_json_are_hashed_not_stored() {
    let root = ledger_root().await;
    let raw = format!(
        "token={} {}",
        "sk-SYNTHZQ7notjson",
        secret("Unix private path")
    );

    call(&root, &raw).await.expect("the call is ledgered");

    let rows = operation_rows(&root).await;
    assert_eq!(rows[0].0, expected_args_hash(&Value::String(raw)));
    let text = persisted_text(&root).await;
    assert!(
        find_secret(&text).is_none(),
        "the ledger keeps the raw string"
    );
    assert_nothing_persisted(&root, &text);
}

/// A-10: a large nested structure is hashed and ledgered well inside the suite budget, and the
/// digest stays the size of a SHA-256 whatever the input size.
#[tokio::test]
async fn a10_large_nested_arguments_stay_within_the_suite_budget() {
    let root = ledger_root().await;
    let arguments = json!({
        "items": (0..4_000)
            .map(|index| json!({ "id": index, "path": secret("Unix private path"), "tags": ["a", "b", index] }))
            .collect::<Vec<_>>(),
        "transcript": "x".repeat(1024 * 1024),
    });
    let wire = arguments.to_string();
    assert!(wire.len() > 1024 * 1024, "the fixture is larger than 1 MiB");

    let started = Instant::now();
    call(&root, &wire)
        .await
        .expect("the large call is ledgered");
    let elapsed = started.elapsed();

    let rows = operation_rows(&root).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0.len(), 64);
    assert_eq!(rows[0].0, expected_args_hash(&arguments));
    assert!(
        elapsed < Duration::from_secs(10),
        "one large call took {elapsed:?}, far outside the suite budget"
    );
    assert_nothing_persisted(&root, &persisted_text(&root).await);
}
