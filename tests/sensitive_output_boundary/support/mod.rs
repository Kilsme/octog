// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Support code for the sensitive-output boundary tests (octog/octog#63).
//!
//! Nothing here changes product behaviour. The module provides:
//!
//! - a catalog of synthetic sensitive values and the assertion that a rendered output does not
//!   contain them (every value is invented; no real token or host path is used);
//! - a `tracing` subscriber that records every event and span field as structured
//!   `(name, value)` pairs, including fields recorded after the span was created;
//! - an independent Canonical JSON + SHA-256 oracle for the ledger `args_hash` invariant;
//! - a helper that re-runs one test inside a child process whose environment holds a credential;
//! - the environment fixture a spawned child uses to report its own argv and environment.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use sha2::{Digest, Sha256};
use tracing::field::Visit;
use tracing::span::{Attributes, Id, Record as SpanRecord};
use tracing::subscriber::DefaultGuard;
use tracing::{Event, Metadata, Subscriber};

/// Fragment shared by every synthetic secret. It is not hexadecimal, so a digest cannot contain
/// it by coincidence.
pub const CANARY: &str = "SYNTHZQ7";

/// One synthetic sensitive value and the category it stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Secret {
    /// Category shown in assertion messages.
    pub kind: &'static str,
    /// The synthetic value.
    pub value: &'static str,
}

/// Every synthetic secret that a surface must reject or redact.
pub const SECRETS: &[Secret] = &[
    Secret {
        kind: "key assignment",
        value: "api_key=sk-SYNTHZQ7abcdefghijklmnopqrstuvwxyz0123456789",
    },
    Secret {
        kind: "bearer token",
        value: "Bearer SYNTHZQ7syntheticbearertokenabcdefghijklmnop",
    },
    Secret {
        kind: "URL credential",
        value: "https://synthetic-user:SYNTHZQ7-password@registry.example.invalid/feed",
    },
    Secret {
        kind: "Unix private path",
        value: "/home/synthetic-user/.ssh/SYNTHZQ7_id_ed25519",
    },
    Secret {
        kind: "Windows private path",
        value: r"C:\Users\synthetic-user\.ssh\SYNTHZQ7_id_rsa",
    },
    Secret {
        kind: "raw transcript",
        value: "\"content\": \"SYNTHZQ7 the assistant answer, verbatim\"",
    },
];

/// A synthetic secret of one category, for callers that need a single value.
pub fn secret(kind: &str) -> &'static str {
    SECRETS
        .iter()
        .find(|secret| secret.kind == kind)
        .unwrap_or_else(|| panic!("no synthetic secret of kind `{kind}`"))
        .value
}

/// The first synthetic secret that appears in `rendered`, if any.
pub fn find_secret(rendered: &str) -> Option<&'static str> {
    SECRETS
        .iter()
        .find(|secret| rendered.contains(secret.value))
        .map(|secret| secret.kind)
}

/// Fails when `rendered` contains a synthetic secret.
///
/// The check is on the exact fixture values, not on a pattern: a surface passes only when the
/// injected material is gone, and a legitimately redacted output is not reported as a failure.
pub fn assert_no_secret(rendered: &str, surface: &str) {
    if let Some(kind) = find_secret(rendered) {
        panic!("{surface} contains the synthetic {kind}");
    }
}

/// Fails when `rendered` still contains the shared fragment of a fixture (a value that was cut,
/// escaped or re-encoded on its way through a surface).
pub fn assert_no_canary(rendered: &str, surface: &str) {
    assert!(
        !rendered.contains(CANARY),
        "{surface} still carries fixture material"
    );
}

// ---------------------------------------------------------------------------
// tracing capture
// ---------------------------------------------------------------------------

/// One structured field: the name and the rendered value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedField {
    /// Field name. A dynamic field name is recorded here, not merged into the value.
    pub name: String,
    /// Value as the subscriber that produced it rendered it.
    pub value: String,
}

/// What kind of `tracing` call site produced a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapturedKind {
    /// An event.
    Event,
    /// A span, with the fields present when it was created or recorded later.
    Span,
}

/// One event or span with its structured fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Captured {
    /// Event or span.
    pub kind: CapturedKind,
    /// Level of the call site.
    pub level: String,
    /// Span name, or the call site (`file:line`) of an event. The message of an event is one of
    /// its fields and is named `message`.
    pub name: String,
    /// Fields in recording order.
    pub fields: Vec<CapturedField>,
}

impl Captured {
    /// Values of the field called `name`.
    pub fn values(&self, name: &str) -> Vec<&str> {
        self.fields
            .iter()
            .filter(|field| field.name == name)
            .map(|field| field.value.as_str())
            .collect()
    }
}

/// Records every event and span field of the thread it is installed on.
///
/// The product has no logging dependency beyond `tracing`, so the tests install their own
/// subscriber instead of adding `tracing-subscriber`. It is installed for the current thread
/// only, so parallel tests never see each other's records.
pub struct Capture {
    records: Arc<Mutex<Vec<Captured>>>,
    guard: Option<DefaultGuard>,
}

impl Capture {
    /// Installs the capture for the current thread until the returned value is dropped.
    pub fn install() -> Self {
        let subscriber = CaptureSubscriber {
            records: Arc::new(Mutex::new(Vec::new())),
            spans: Mutex::new(HashMap::new()),
        };
        let records = Arc::clone(&subscriber.records);
        let guard = tracing::subscriber::set_default(subscriber);
        Self {
            records,
            guard: Some(guard),
        }
    }

    /// A snapshot of what was captured so far.
    pub fn records(&self) -> Vec<Captured> {
        self.records.lock().expect("capture lock").clone()
    }

    /// The captured fields that carry a synthetic secret, as `kind \`name\` field \`field\``.
    pub fn leaked_fields(&self) -> Vec<String> {
        self.records()
            .iter()
            .flat_map(|captured| {
                captured
                    .fields
                    .iter()
                    .filter_map(|field| {
                        let name_hit = find_secret(&field.name);
                        let value_hit = find_secret(&field.value);
                        let fragment = field.name.contains(CANARY) || field.value.contains(CANARY);
                        (name_hit.is_some() || value_hit.is_some() || fragment).then(|| {
                            let kind = name_hit.or(value_hit).unwrap_or("fixture fragment");
                            format!(
                                "{kind} in {} `{}` field `{}`",
                                match captured.kind {
                                    CapturedKind::Event => "event",
                                    CapturedKind::Span => "span",
                                },
                                captured.name,
                                field.name
                            )
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // Dropping the guard restores the previous thread default.
        let _ = self.guard.take();
    }
}

struct CaptureSubscriber {
    records: Arc<Mutex<Vec<Captured>>>,
    /// Span id to the index of its record.
    spans: Mutex<HashMap<Id, usize>>,
}

impl CaptureSubscriber {
    fn push(&self, captured: Captured) -> usize {
        let mut records = self.records.lock().expect("capture lock");
        records.push(captured);
        records.len() - 1
    }
}

impl Subscriber for CaptureSubscriber {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, attributes: &Attributes<'_>) -> Id {
        let mut visitor = FieldVisitor::default();
        attributes.record(&mut visitor);
        let index = self.push(Captured {
            kind: CapturedKind::Span,
            level: attributes.metadata().level().to_string(),
            name: attributes.metadata().name().to_string(),
            fields: visitor.fields,
        });
        let id = next_span_id();
        self.spans
            .lock()
            .expect("span map")
            .insert(id.clone(), index);
        id
    }

    fn record(&self, id: &Id, values: &SpanRecord<'_>) {
        let mut visitor = FieldVisitor::default();
        values.record(&mut visitor);
        let index = self.spans.lock().expect("span map").get(id).copied();
        if let Some(index) = index {
            self.records.lock().expect("capture lock")[index]
                .fields
                .extend(visitor.fields);
        }
    }

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut visitor = FieldVisitor::default();
        event.record(&mut visitor);
        self.push(Captured {
            kind: CapturedKind::Event,
            level: event.metadata().level().to_string(),
            name: event.metadata().name().to_string(),
            fields: visitor.fields,
        });
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

fn next_span_id() -> Id {
    static NEXT: Mutex<u64> = Mutex::new(1);
    let mut next = NEXT.lock().expect("span id lock");
    let id = *next;
    *next += 1;
    Id::from_u64(id)
}

#[derive(Default)]
struct FieldVisitor {
    fields: Vec<CapturedField>,
}

impl FieldVisitor {
    fn push(&mut self, field: &tracing::field::Field, value: impl fmt::Display) {
        self.fields.push(CapturedField {
            name: field.name().to_string(),
            value: value.to_string(),
        });
    }
}

impl Visit for FieldVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.push(field, value);
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.push(field, value);
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.push(field, value);
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.push(field, value);
    }

    fn record_i128(&mut self, field: &tracing::field::Field, value: i128) {
        self.push(field, value);
    }

    fn record_u128(&mut self, field: &tracing::field::Field, value: u128) {
        self.push(field, value);
    }

    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        self.push(field, value);
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        self.push(field, format_args!("{value:?}"));
    }
}

// ---------------------------------------------------------------------------
// ledger digest oracle
// ---------------------------------------------------------------------------

/// Canonical JSON written for this test alone (spec section 11): object keys sorted by their
/// UTF-8 bytes, arrays kept in order, scalars in their only JSON form.
///
/// The ledger tests compare the persisted `args_hash` with a digest computed here, so a change
/// in the product encoder that stops matching the specification fails the test instead of being
/// confirmed by the product's own encoder.
pub fn canonical_json(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(true) => "true".to_string(),
        Value::Bool(false) => "false".to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => Value::String(text.clone()).to_string(),
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",")
        ),
        Value::Object(map) => {
            let mut members: Vec<(&String, &Value)> = map.iter().collect();
            members.sort_unstable_by(|(left, _), (right, _)| left.as_bytes().cmp(right.as_bytes()));
            format!(
                "{{{}}}",
                members
                    .into_iter()
                    .map(|(key, value)| {
                        format!("{}:{}", Value::String(key.clone()), canonical_json(value))
                    })
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
    }
}

/// Lowercase SHA-256 hex digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The `args_hash` the ledger must persist for `arguments`: SHA-256 over Canonical JSON.
pub fn expected_args_hash(arguments: &Value) -> String {
    sha256_hex(canonical_json(arguments).as_bytes())
}

// ---------------------------------------------------------------------------
// child-process fixtures
// ---------------------------------------------------------------------------

/// Marks the child process that runs a test as the driver (the one with a credential in its
/// environment). Absent in a normal `cargo test` run.
pub const DRIVER_MODE: &str = "OCTOG_BOUNDARY_TEST_DRIVER";
/// File the driver writes its report to.
pub const DRIVER_REPORT: &str = "OCTOG_BOUNDARY_TEST_REPORT";
/// Name of the credential variable placed in the driver's environment.
pub const HOST_CREDENTIAL: &str = "OCTOG_BOUNDARY_TEST_HOST_CREDENTIAL";
/// Prefix of the argument that tells the spawned fixture where to write what it received.
pub const ENV_FILE_PREFIX: &str = "OCTOGENVFILE=";
/// Prefix of the argument that names the data directory the ACP profile must live under.
pub const DATA_DIR_PREFIX: &str = "OCTOGDATADIR=";
/// Name of the synthetic credential variable a server configuration may pass on explicitly.
pub const CONFIGURED_CREDENTIAL: &str = "OCTOG_BOUNDARY_TEST_CONFIGURED_CREDENTIAL";

/// Which process the test body is running in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// A normal test run: it starts the driver and judges the driver's report.
    Coordinator,
    /// The child process started by the coordinator; its environment holds the credentials.
    Driver,
}

/// The role of the current process.
///
/// A process spawned by the product is the fixture, whatever its environment holds: that order
/// keeps a fixture from acting as a driver when a mutation lets the host environment through.
pub fn role() -> Role {
    let is_fixture = std::env::args().any(|argument| argument.starts_with(ENV_FILE_PREFIX));
    if is_fixture || std::env::var_os(DRIVER_MODE).is_none() {
        Role::Coordinator
    } else {
        Role::Driver
    }
}

/// Re-runs the test called `name` in a child process with `secrets` in its environment and
/// returns the JSON report that run published with [`publish`].
///
/// The test binary is its own child, so no script, shell or extra binary is needed. The
/// environment of the test process is never modified: other tests running in parallel cannot
/// observe the credential.
pub fn drive(name: &str, secrets: &[(&str, &str)]) -> Value {
    let dir = tempfile::TempDir::new().expect("driver directory");
    let report = dir.path().join("report.json");
    let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
    command
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(DRIVER_MODE, "1")
        .env(DRIVER_REPORT, &report);
    for (name, value) in secrets {
        command.env(name, value);
    }
    let output = command.output().expect("start the driver run");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "the driver run of `{name}` failed:\n{stderr}"
    );
    let text = std::fs::read_to_string(&report).unwrap_or_else(|error| {
        panic!(
            "the driver run of `{name}` published no report ({error}); its output was:\n{stderr}"
        )
    });
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("the driver report of `{name}` is not JSON: {error}"))
}

/// Driver side: publishes `report` for the coordinator.
pub fn publish(report: &Value) {
    let path = std::env::var_os(DRIVER_REPORT).expect("the driver has a report path");
    std::fs::write(path, report.to_string()).expect("write the driver report");
}

/// Reports the argv and environment of a spawned fixture process and returns its path.
///
/// A product spawn site is given this test binary as its command, with `OCTOGENVFILE=<path>`
/// among its arguments. When the process sees that argument it writes what it received and
/// returns `Some`; in any other run it returns `None` and the test continues normally.
pub fn report_fixture_environment() -> Option<PathBuf> {
    let target = std::env::args().find(|argument| argument.starts_with(ENV_FILE_PREFIX))?
        [ENV_FILE_PREFIX.len()..]
        .to_string();
    // Values are not needed to judge the boundary and are dropped before anything is written.
    let environment: BTreeMap<String, ()> = std::env::vars().map(|(name, _)| (name, ())).collect();
    // With `OCTOGDATADIR=<directory>` among its arguments, the process also tells whether
    // every profile directory it received (`HOME`, the `XDG` directories and the per-user
    // equivalents on Windows) lies inside
    // that directory. The values themselves are never written.
    const PROFILE_DIRECTORIES: [&str; 9] = [
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
        "XDG_DATA_HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "TEMP",
        "TMP",
    ];
    let data_dir = std::env::args()
        .find(|argument| argument.starts_with(DATA_DIR_PREFIX))
        .map(|argument| argument[DATA_DIR_PREFIX.len()..].to_string());
    let profile_dirs = data_dir.map(|data_dir| {
        std::env::vars()
            .filter(|(name, _)| PROFILE_DIRECTORIES.contains(&name.as_str()))
            .map(|(_, value)| PathBuf::from(value))
            .all(|value| value.starts_with(&data_dir))
    });
    let report = serde_json::json!({
        "argv": std::env::args().collect::<Vec<_>>(),
        "env_names": environment.into_keys().collect::<Vec<_>>(),
        "profile_dirs_in_data_dir": profile_dirs,
    });
    std::fs::write(&target, report.to_string()).expect("write the fixture environment");
    Some(PathBuf::from(target))
}

/// Environment variable names that every child may keep, by product contract.
pub fn common_host_allowlist() -> &'static [&'static str] {
    &["PATH", "LANG", "LC_ALL", "TERM"]
}
