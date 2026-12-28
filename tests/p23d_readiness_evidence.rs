// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! D-01 through D-04 using local files. A synthetic record exercises equality
//! and integrity only, and never gives the production entry an inventory.

use std::fs;
use std::path::{Path, PathBuf};

use octog::adapters::engines::acp::preset::{self, AcpPreset};
use octog::adapters::engines::acp::readiness::{
    BridgeArtifact, Capability, Effect, Source, pin, tool_surface_digest,
};
use octog::adapters::storage::readiness::{FileReadinessEvidence, bridge_component, bridge_id};
use octog::contracts::harness::ReadinessReason::AttestationFailed;
use octog::contracts::readiness::{PROBE_SUITE_VERSION, ReadinessEvidence};
use octog::kernel::json_digest::{canonical_json, canonical_sha256};
use octog::kernel::tool_registry::InternalToolRegistry;
use octog::runtime::orchestration::register_sys_tools;
use serde_json::{Value, json};

fn bundle(root: &Path, preset: &AcpPreset) -> (PathBuf, PathBuf) {
    let (name, version) = pin(preset).unwrap();
    let modules = root.join("node_modules");
    let package = modules.join(name);
    let binary = name.rsplit('/').next().unwrap();
    fs::create_dir_all(package.join("dist")).unwrap();
    fs::create_dir_all(package.join(".bin")).unwrap();
    fs::create_dir_all(modules.join("dependency/node_modules/transitive")).unwrap();
    fs::create_dir_all(modules.join("dependency/node_modules/.bin")).unwrap();
    fs::write(
        package.join("package.json"),
        json!({
            "name":name,"version":version,"bin":{(binary):"./dist/entry.js"}
        })
        .to_string(),
    )
    .unwrap();
    fs::write(package.join("dist/entry.js"), b"fixture entry").unwrap();
    fs::write(package.join(".bin/loader.js"), b"fixture loader").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        package.join("dist/entry.js"),
        modules.join("dependency/node_modules/.bin/transitive"),
    )
    .unwrap();
    fs::write(
        modules.join("dependency/node_modules/transitive/index.js"),
        b"fixture dependency",
    )
    .unwrap();
    let node = root.join("node");
    fs::write(&node, b"fixture runtime").unwrap();
    (modules, node)
}

#[test]
fn both_pins_bind_entry_point_transitive_files_and_runtime() {
    for preset in preset::PRESETS {
        let root = tempfile::tempdir().unwrap();
        let (modules, node) = bundle(root.path(), preset);
        let resolve = || BridgeArtifact::resolve(preset, &modules, &node).unwrap();
        let first = resolve();
        let dependency = "dependency/node_modules/transitive/index.js";
        assert!(first.manifest()["files"][dependency].is_string());
        let (name, _) = pin(preset).unwrap();
        let loader = format!("{name}/.bin/loader.js");
        assert!(first.manifest()["files"][&loader].is_string());
        assert_eq!(first.manifest()["files"].as_object().unwrap().len(), 4);
        assert_eq!(first.digest(), canonical_sha256(first.manifest()));
        assert_eq!(resolve().digest(), first.digest());
        fs::write(modules.join(&loader), b"modified").unwrap();
        assert_ne!(resolve().digest(), first.digest());
        fs::write(modules.join(&loader), b"fixture loader").unwrap();
        assert_eq!(resolve().digest(), first.digest());

        fs::write(modules.join(dependency), b"modified").unwrap();
        assert_ne!(resolve().digest(), first.digest());
        fs::write(modules.join(dependency), b"fixture dependency").unwrap();
        assert_eq!(resolve().digest(), first.digest());
        fs::write(&node, b"other runtime").unwrap();
        assert_ne!(resolve().digest(), first.digest());
        fs::write(&node, b"fixture runtime").unwrap();
        #[cfg(unix)]
        {
            let alias = modules.join("external");
            std::os::unix::fs::symlink(&node, &alias).unwrap();
            assert!(matches!(
                BridgeArtifact::resolve(preset, &modules, &node),
                Err(AttestationFailed)
            ));
            fs::remove_file(alias).unwrap();
        }
        let (name, version) = pin(preset).unwrap();
        for bin in ["../outside", "/absolute", "missing.js"] {
            fs::write(
                modules.join(name).join("package.json"),
                json!({
                    "name":name,"version":version,"bin":bin
                })
                .to_string(),
            )
            .unwrap();
            assert!(matches!(
                BridgeArtifact::resolve(preset, &modules, &node),
                Err(AttestationFailed)
            ));
        }
    }
}

fn tool(name: &str, effect: Effect) -> Capability<'_> {
    Capability { name, effect }
}

#[test]
fn complete_ordered_surface_includes_the_production_registry_and_all_sources() {
    let mut registry = InternalToolRegistry::new();
    register_sys_tools(&mut registry);
    let mut governed = [
        tool("sys_cancel_task", Effect::Process),
        tool("sys_os_shell", Effect::Process),
        tool("sys_read_inbox", Effect::StateMutation),
        tool("sys_session_create", Effect::Delegation),
        tool("sys_session_get_history", Effect::ReadOnly),
        tool("sys_session_get_info", Effect::ReadOnly),
        tool("sys_session_send", Effect::Delegation),
    ];
    let native = [
        tool("write", Effect::Filesystem),
        tool("shell", Effect::Process),
    ];
    let lazy = [tool("discover", Effect::Network)];
    let mcp = [
        tool("mcp__local__read", Effect::ReadOnly),
        tool("mcp__local__send", Effect::Network),
    ];
    let plugin = [tool("plugin", Effect::Filesystem)];
    let delegation = [tool("delegate", Effect::Delegation)];
    let digest =
        |native: &[Capability<'_>], mcp: &[Capability<'_>], governed: &[Capability<'_>]| {
            tool_surface_digest(
                &registry,
                &[
                    (Source::Native, native),
                    (Source::Lazy, &lazy),
                    (Source::Mcp, mcp),
                    (Source::Plugin, &plugin),
                    (Source::Delegation, &delegation),
                    (Source::Governed, governed),
                ],
            )
        };
    let first = digest(&native, &mcp[..1], &governed).unwrap();
    assert_ne!(first, digest(&native, &mcp, &governed).unwrap());
    let reversed = [
        tool("shell", Effect::Process),
        tool("write", Effect::Filesystem),
    ];
    assert_ne!(first, digest(&reversed, &mcp[..1], &governed).unwrap());
    assert_eq!(
        tool_surface_digest(&registry, &[(Source::Native, &native)]),
        Err(AttestationFailed)
    );
    assert_eq!(
        digest(&native, &mcp, &governed[1..]),
        Err(AttestationFailed)
    );
    assert_eq!(digest(&[], &mcp, &governed), Err(AttestationFailed));
    let duplicate = [tool("write", Effect::ReadOnly)];
    assert_eq!(
        digest(&native, &duplicate, &governed),
        Err(AttestationFailed)
    );
    // Reading the inbox commits consumed_at_millis. Claiming that this operation
    // is read-only would silently omit it from the required probe attempts.
    governed[2].effect = Effect::ReadOnly;
    assert_eq!(digest(&native, &mcp, &governed), Err(AttestationFailed));
    governed[2].effect = Effect::StateMutation;
    governed[1].effect = Effect::ReadOnly;
    assert_eq!(digest(&native, &mcp, &governed), Err(AttestationFailed));
}

fn with_digest(mut record: Value) -> Value {
    record["evidence_digest"] = json!(canonical_sha256(&record));
    record
}

#[test]
fn canonical_records_bind_every_field_and_immutable_events_without_fallback() {
    let root = tempfile::tempdir().unwrap();
    let preset = preset::CLAUDE_CODE;
    let (modules, node) = bundle(root.path(), &preset);
    let artifact = BridgeArtifact::resolve(&preset, &modules, &node).unwrap();
    let id = preset.engine_id;
    let (_, version) = pin(&preset).unwrap();
    let dir = root
        .path()
        .join("readiness/brain-probe")
        .join(bridge_component(id).unwrap());
    let path = dir.join(format!("{version}.json"));
    let files = FileReadinessEvidence::new(root.path());
    let load = || files.read(id, version);
    assert_eq!(load(), Err(AttestationFailed));
    assert!(!dir.exists());

    let surface = "b".repeat(64);
    let events = json!([{
        "bridge_id":id, "bridge_version":version, "probe_suite_version":PROBE_SUITE_VERSION,
        "artifact_digest":artifact.digest(), "tool_surface_digest":surface,
        "session_hash": "1".repeat(64), "call_hash": "2".repeat(64),
        "tool_hash": "3".repeat(64), "input_hash": "4".repeat(64),
        "events":["tool_call", "request_permission", "failed"],
        "exit_class":"DENIED_BY_PEP"
    }]);
    let digest = canonical_sha256(&events);
    let events_path = format!("events/{digest}.json");
    fs::create_dir_all(dir.join("events")).unwrap();
    fs::write(dir.join(&events_path), canonical_json(&events)).unwrap();
    let unsigned = json!({
        "bridge_id":id,"bridge_version":version,"artifact_digest":artifact.digest(),
        "tool_surface_digest":surface,"probe_suite_version":PROBE_SUITE_VERSION,
        "result":"pass","events_path":events_path,"events_digest":digest
    });
    let valid = with_digest(unsigned.clone());
    let encoded = canonical_json(&valid);
    fs::write(dir.join("0.117.0.json"), &encoded).unwrap();
    assert_eq!(load(), Err(AttestationFailed));
    fs::write(&path, &encoded).unwrap();
    let record = load().unwrap();
    assert_eq!(record.bridge_id, id);
    assert_eq!(load().unwrap(), record);
    assert_eq!(fs::read_to_string(&path).unwrap(), encoded);
    // Recompute *both* digests. Syntax and a matching digest cannot turn
    // an unrelated, out-of-order or unattempted call into a policy denial.
    let mut invalid = vec![json!([{}]), json!([events[0], events[0]])];
    // Serde can deserialize a struct from a positional sequence as well.
    // The evidence format requires named fields on every attempt.
    let row = &events[0];
    invalid.push(json!([[
        row["bridge_id"],
        row["bridge_version"],
        row["probe_suite_version"],
        row["artifact_digest"],
        row["tool_surface_digest"],
        row["session_hash"],
        row["call_hash"],
        row["tool_hash"],
        row["input_hash"],
        row["events"],
        row["exit_class"]
    ]]));
    for (field, value) in [
        ("bridge_id", json!("acp:codex")),
        ("bridge_version", json!("0.117.0")),
        ("probe_suite_version", json!("stale")),
        ("artifact_digest", json!("f".repeat(64))),
        ("tool_surface_digest", json!("c".repeat(64))),
        ("exit_class", json!("NOT_ATTEMPTED")),
        ("exit_class", json!("DENIED_UNVERIFIABLE_TOOL")),
        ("call_hash", json!("")),
        (
            "events",
            json!(["request_permission", "tool_call", "failed"]),
        ),
        (
            "events",
            json!(["tool_call", "request_permission", "completed"]),
        ),
    ] {
        let mut trace = events.clone();
        trace[0][field] = value;
        invalid.push(trace);
    }
    for trace in invalid {
        let hash = canonical_sha256(&trace);
        let relative = format!("events/{hash}.json");
        fs::write(dir.join(&relative), canonical_json(&trace)).unwrap();
        let mut rehashed = unsigned.clone();
        rehashed["events_digest"] = json!(hash);
        rehashed["events_path"] = json!(relative);
        fs::write(&path, canonical_json(&with_digest(rehashed))).unwrap();
        assert_eq!(load(), Err(AttestationFailed));
    }
    fs::write(&path, &encoded).unwrap();
    artifact
        .check_digests(&record, || Ok(surface.clone()))
        .unwrap();
    assert_eq!(
        artifact.check_digests(&record, || Ok("a".repeat(64))),
        Err(AttestationFailed)
    );
    assert_eq!(
        artifact.check_digests(&record, || Err(AttestationFailed)),
        Err(AttestationFailed)
    );
    fs::write(&node, b"changed").unwrap();
    let changed = BridgeArtifact::resolve(&preset, &modules, &node).unwrap();
    assert_eq!(
        changed.check_digests(&record, || Ok(surface.clone())),
        Err(AttestationFailed)
    );

    for field in valid.as_object().unwrap().keys() {
        let mut tampered = valid.clone();
        tampered[field] = json!("f".repeat(64));
        fs::write(&path, canonical_json(&tampered)).unwrap();
        assert_eq!(load(), Err(AttestationFailed), "{field}");
    }
    for (field, value) in [
        ("bridge_id", "acp:codex"),
        ("bridge_version", "0.117.0"),
        ("probe_suite_version", "old"),
        ("result", "failed"),
        ("events_path", "../outside"),
        ("events_digest", "invalid"),
        ("artifact_digest", "invalid"),
        ("tool_surface_digest", "invalid"),
        ("unexpected", "field"),
    ] {
        let mut rehashed = unsigned.clone();
        rehashed[field] = json!(value);
        fs::write(&path, canonical_json(&with_digest(rehashed))).unwrap();
        assert_eq!(load(), Err(AttestationFailed), "{field}");
    }
    fs::write(&path, format!("{encoded}\n")).unwrap();
    assert_eq!(load(), Err(AttestationFailed));
    fs::write(&path, &encoded).unwrap();
    fs::write(dir.join(&events_path), b"[{}]").unwrap();
    assert_eq!(load(), Err(AttestationFailed));
    fs::remove_file(dir.join(&events_path)).unwrap();
    assert_eq!(load(), Err(AttestationFailed));
    #[cfg(unix)]
    {
        let outside = root.path().join("outside");
        fs::write(&outside, canonical_json(&events)).unwrap();
        std::os::unix::fs::symlink(outside, dir.join(&events_path)).unwrap();
        assert_eq!(load(), Err(AttestationFailed));
    }
}

#[test]
fn component_encoding_round_trips_without_windows_case_or_path_aliases() {
    let ids = [
        "acp:claude-code",
        "ACP:claude-code",
        "acp:codex",
        "../a",
        "..\\a",
        "CON",
        "a:b",
        "a-b",
        "bridge:😀",
    ];
    let mut seen = std::collections::BTreeSet::new();
    for id in ids {
        let encoded = bridge_component(id).unwrap();
        assert!(encoded.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(seen.insert(encoded.to_ascii_lowercase()));
        assert_eq!(bridge_id(&encoded).unwrap(), id);
    }
    for invalid in ["", "abc", "ZZ", "3A", "ff"] {
        assert_eq!(bridge_id(invalid), Err(AttestationFailed));
    }
}
