// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! P23-B B-06 acceptance: harness plugin discovery vs trust vs enablement (RFC 0006 §2.6 item 3).
//!
//! Every case runs on temporary directories and parses manifests only; no launcher is executed.

use std::path::{Path, PathBuf};

use octog::adapters::engines::acp::descriptor::{Resolution, resolve};
use octog::adapters::engines::acp::plugin::{PluginDiscovery, load};
use octog::contracts::harness::{PluginEnablement, PluginLoadResult};

const GOOD_MANIFEST: &str = "
id: acp:pi
transport: acp-stdio
command: pi
args: [\"--acp\"]
env: [PI_CONFIG_DIR]
aliases: [\"pi\"]
capabilities:
  system_prompt: append
  mcp_injection: true
";

fn write_plugin(root: &Path, source: &str, name: &str, manifest: &str) -> PathBuf {
    let dir = root.join(source).join(name);
    std::fs::create_dir_all(&dir).expect("mkdir plugin");
    std::fs::write(dir.join("plugin.yaml"), manifest).expect("write manifest");
    dir
}

fn discovery(user: Option<&Path>) -> PluginDiscovery {
    PluginDiscovery {
        user_level_dir: user.map(Path::to_path_buf),
        cli_enabled: Vec::new(),
        allowlisted: Vec::new(),
    }
}

fn row<'a>(
    load: &'a octog::adapters::engines::acp::plugin::PluginLoad,
    path: &Path,
) -> &'a octog::contracts::harness::PluginLoadAudit {
    load.audit
        .iter()
        .find(|row| Path::new(&row.source_path) == path)
        .unwrap_or_else(|| panic!("no audit row for {}", path.display()))
}

/// Review P2: an alias that collides with another plugin's id (or alias) is quarantined at load
/// time, so `resolve` can never hand out the wrong launcher.
#[test]
fn alias_colliding_with_another_plugin_name_is_quarantined() {
    let dir = tempfile::TempDir::new().expect("temp");
    write_plugin(
        dir.path(),
        "user/plugins",
        "a-first",
        "id: acp:a\ntransport: acp-stdio\ncommand: a\naliases: [\"acp:z\", \"shared\"]\n",
    );
    let z = write_plugin(
        dir.path(),
        "user/plugins",
        "b-second",
        "id: acp:z\ntransport: acp-stdio\ncommand: z\n",
    );
    let dup = write_plugin(
        dir.path(),
        "user/plugins",
        "c-third",
        "id: acp:dup\ntransport: acp-stdio\ncommand: d\naliases: [\"shared\"]\n",
    );
    let user = dir.path().join("user/plugins");
    let loaded = load(&discovery(Some(&user)));
    // Directory order is deterministic (sorted), so `acp:a` claims `acp:z` first and `acp:z` is
    // the loser on its own id; both outcomes are audited and no name is owned twice.
    let ids: Vec<String> = loaded.descriptors.keys().cloned().collect();
    assert_eq!(ids, vec!["acp:a".to_string()]);
    assert_eq!(row(&loaded, &z).result, PluginLoadResult::Quarantined);
    assert!(row(&loaded, &z).reason.contains("`acp:z`"));
    assert_eq!(row(&loaded, &dup).result, PluginLoadResult::Quarantined);
    assert!(row(&loaded, &dup).reason.contains("`shared`"));
    assert_eq!(loaded.audit.len(), 3);
}

/// Post-merge review P2: a manifest quarantined for a name collision keeps every other name it
/// declared. The collision branch is the only quarantine branch that did not write `owner`, so
/// a lower-priority source could take over the id and aliases an allowlisted plugin had claimed.
#[test]
fn collision_quarantined_manifest_reserves_its_other_names() {
    let dir = tempfile::TempDir::new().expect("temp");
    let cli_a = write_plugin(
        dir.path(),
        "ws/a",
        "a",
        "id: acp:a\ntransport: acp-stdio\ncommand: a\naliases: [\"shared\"]\n",
    );
    let allow_b = write_plugin(
        dir.path(),
        "ws/b",
        "b",
        "id: acp:b\ntransport: acp-stdio\ncommand: b\naliases: [\"shared\", \"beta\"]\n",
    );
    let user_c = write_plugin(
        dir.path(),
        "user/plugins",
        "c",
        "id: acp:b\ntransport: acp-stdio\ncommand: c\n",
    );
    let user_d = write_plugin(
        dir.path(),
        "user/plugins",
        "d",
        "id: acp:d\ntransport: acp-stdio\ncommand: d\naliases: [\"beta\"]\n",
    );
    let user = dir.path().join("user/plugins");
    let mut discovery = discovery(Some(&user));
    discovery.cli_enabled.push(cli_a.clone());
    discovery.allowlisted.push(allow_b.clone());
    let loaded = load(&discovery);

    let loser = row(&loaded, &allow_b);
    assert_eq!(loser.result, PluginLoadResult::Quarantined);
    assert!(loser.reason.contains("`shared`"), "{}", loser.reason);
    assert_eq!(row(&loaded, &cli_a).result, PluginLoadResult::Loaded);

    // `acp:b` is the allowlisted plugin's own id and `beta` is its alias: neither may be
    // taken over by a lower-priority source.
    let c = row(&loaded, &user_c);
    assert_eq!(c.result, PluginLoadResult::Quarantined);
    assert!(c.reason.contains("rejected"), "{}", c.reason);
    let d = row(&loaded, &user_d);
    assert_eq!(d.result, PluginLoadResult::Quarantined);
    assert!(d.reason.contains("`beta`"), "{}", d.reason);

    let ids: Vec<String> = loaded.descriptors.keys().cloned().collect();
    assert_eq!(ids, vec!["acp:a".to_string()]);
    // `shared` answers to its loaded owner `acp:a`; the allowlisted plugin's own names stay
    // unresolved rather than falling back to a lower-priority source.
    for name in ["acp:b", "beta"] {
        assert!(
            matches!(resolve(name, &loaded.list()), Resolution::Unresolved(_)),
            "{name} must stay reserved"
        );
    }
    assert!(matches!(
        resolve("shared", &loaded.list()),
        Resolution::Resolved(descriptor) if descriptor.id == "acp:a"
    ));
}

/// Review P2: a plugin may not shadow a built-in id or one of the RFC aliases owned by a built-in.
#[test]
fn plugin_shadowing_a_builtin_name_is_quarantined() {
    let dir = tempfile::TempDir::new().expect("temp");
    let by_id = write_plugin(
        dir.path(),
        "user/plugins",
        "x",
        "id: acp:claude-code\ntransport: acp-stdio\ncommand: x\n",
    );
    let by_alias = write_plugin(
        dir.path(),
        "user/plugins",
        "y",
        "id: acp:y\ntransport: acp-stdio\ncommand: y\naliases: [\"codex-native\"]\n",
    );
    let user = dir.path().join("user/plugins");
    let loaded = load(&discovery(Some(&user)));
    assert!(loaded.list().is_empty());
    assert!(row(&loaded, &by_id).reason.contains("built-in"));
    assert!(row(&loaded, &by_alias).reason.contains("`codex-native`"));
}

/// RFC 0006 D7 (P23-C C-15): a plugin may declare its model vendor; a declared vendor is a
/// non-blank string, and the built-in presets carry theirs.
#[test]
fn plugin_manifest_declares_an_optional_model_vendor() {
    let dir = tempfile::TempDir::new().expect("temp");
    let user = dir.path().join("user/plugins");
    write_plugin(
        dir.path(),
        "user/plugins",
        "v",
        "id: acp:v\ntransport: acp-stdio\ncommand: v\nvendor: acme\n",
    );
    write_plugin(
        dir.path(),
        "user/plugins",
        "s",
        "id: acp:s\ntransport: acp-stdio\ncommand: s\n",
    );
    let loaded = load(&discovery(Some(&user)));
    let by_id = |id: &str| {
        loaded
            .list()
            .into_iter()
            .find(|descriptor| descriptor.id == id)
            .unwrap_or_else(|| panic!("no descriptor {id}"))
    };
    assert_eq!(by_id("acp:v").vendor.as_deref(), Some("acme"));
    assert_eq!(by_id("acp:s").vendor, None, "vendor is optional");
    let empty = write_plugin(
        dir.path(),
        "user/plugins",
        "e",
        "id: acp:e\ntransport: acp-stdio\ncommand: e\nvendor: \"\"\n",
    );
    assert_eq!(
        octog::adapters::engines::acp::plugin::parse_manifest(empty.to_str().unwrap()).unwrap_err(),
        "vendor must not be empty"
    );
    let listed = write_plugin(
        dir.path(),
        "user/plugins",
        "l",
        "id: acp:l\ntransport: acp-stdio\ncommand: l\nvendor: [a]\n",
    );
    assert_eq!(
        octog::adapters::engines::acp::plugin::parse_manifest(listed.to_str().unwrap())
            .unwrap_err(),
        "vendor must be a string"
    );
    let builtins: Vec<(String, Option<String>)> =
        octog::adapters::engines::acp::descriptor::builtins()
            .into_iter()
            .map(|descriptor| (descriptor.id, descriptor.vendor))
            .collect();
    assert!(builtins.contains(&("acp:claude-code".to_string(), Some("anthropic".to_string()))));
    assert!(builtins.contains(&("acp:codex".to_string(), Some("openai".to_string()))));
}

/// Review P2: the same path named twice under one source is parsed once, not audited as a
/// self-conflict.
#[test]
fn duplicate_paths_under_one_source_are_parsed_once() {
    let dir = tempfile::TempDir::new().expect("temp");
    let ws = write_plugin(
        dir.path(),
        "agent/.octog/plugins",
        "pi",
        "id: acp:pi\ntransport: acp-stdio\ncommand: pi\n",
    );
    let mut discovery = discovery(None);
    discovery.allowlisted.push(ws.clone());
    discovery.allowlisted.push(ws.clone());
    let loaded = load(&discovery);
    assert_eq!(loaded.list().len(), 1);
    assert_eq!(loaded.audit.len(), 1);
    assert_eq!(row(&loaded, &ws).result, PluginLoadResult::Loaded);
}

/// Review P2 (round 2): a high-priority manifest that declares an id but fails validation still
/// reserves that id; a lower-priority plugin of the same id is not loaded as a silent fallback,
/// while a different-id user-level plugin is unaffected.
#[test]
fn rejected_high_priority_manifest_reserves_its_id() {
    let dir = tempfile::TempDir::new().expect("temp");
    let cli_bad = write_plugin(
        dir.path(),
        "agent/.octog/plugins",
        "pi",
        "id: acp:pi\ntransport: acp-stdio\ncommand: \"\"\n",
    );
    let user_pi = write_plugin(
        dir.path(),
        "user/plugins",
        "pi",
        "id: acp:pi\ntransport: acp-stdio\ncommand: pi\n",
    );
    let user_other = write_plugin(
        dir.path(),
        "user/plugins",
        "other",
        "id: acp:other\ntransport: acp-stdio\ncommand: other\n",
    );
    let user = dir.path().join("user/plugins");
    let mut discovery = discovery(Some(&user));
    discovery.cli_enabled.push(cli_bad.clone());
    let loaded = load(&discovery);

    assert!(
        loaded.descriptors.keys().all(|id| id != "acp:pi"),
        "acp:pi must not fall back to the user-level plugin"
    );
    assert_eq!(row(&loaded, &cli_bad).result, PluginLoadResult::Quarantined);
    let loser = row(&loaded, &user_pi);
    assert_eq!(loser.result, PluginLoadResult::Quarantined);
    assert!(loser.reason.contains("rejected"), "{}", loser.reason);
    assert!(loser.reason.contains(&cli_bad.display().to_string()));
    assert!(loser.reason.contains("cli-argument"));
    // A different id is untouched.
    assert_eq!(row(&loaded, &user_other).result, PluginLoadResult::Loaded);
    assert_eq!(loaded.list().len(), 1);
}

/// Review P2 (review-prs round): a rejected high-priority manifest reserves the *aliases* it
/// declared too, so a lower-priority plugin cannot take an alias over and answer `resolve()` for
/// a name the operator's chosen (but broken) plugin claimed.
#[test]
fn rejected_high_priority_manifest_reserves_its_aliases() {
    let dir = tempfile::TempDir::new().expect("temp");
    let cli_bad = write_plugin(
        dir.path(),
        "ws",
        "pi",
        "id: acp:pi\ntransport: acp-stdio\ncommand: \"\"\naliases: [\"pi\"]\n",
    );
    let user_other = write_plugin(
        dir.path(),
        "user/plugins",
        "other",
        "id: acp:other\ntransport: acp-stdio\ncommand: other\naliases: [\"pi\"]\n",
    );
    let user = dir.path().join("user/plugins");
    let mut discovery = discovery(Some(&user));
    discovery.cli_enabled.push(cli_bad.clone());
    let loaded = load(&discovery);
    assert!(loaded.list().is_empty(), "no plugin may answer for `pi`");
    let loser = row(&loaded, &user_other);
    assert_eq!(loser.result, PluginLoadResult::Quarantined);
    assert!(loser.reason.contains("`pi`"), "{}", loser.reason);
    assert!(loser.reason.contains("rejected"));
    assert!(matches!(
        resolve("pi", &loaded.list()),
        Resolution::Unresolved(_)
    ));
}

/// A rejected manifest whose id cannot be read at all claims nothing.
#[test]
fn unreadable_rejected_manifest_claims_nothing() {
    let dir = tempfile::TempDir::new().expect("temp");
    let cli_bad = write_plugin(
        dir.path(),
        "agent/.octog/plugins",
        "broken",
        "transport: acp-stdio\ncommand: \"\"\n",
    );
    let user_pi = write_plugin(
        dir.path(),
        "user/plugins",
        "pi",
        "id: acp:pi\ntransport: acp-stdio\ncommand: pi\n",
    );
    let user = dir.path().join("user/plugins");
    let mut discovery = discovery(Some(&user));
    discovery.cli_enabled.push(cli_bad.clone());
    let loaded = load(&discovery);
    assert_eq!(row(&loaded, &cli_bad).result, PluginLoadResult::Quarantined);
    assert_eq!(row(&loaded, &user_pi).result, PluginLoadResult::Loaded);
}

/// Post-merge review P2: a manifest that fails strict YAML parsing (duplicate key) still
/// declares exactly one `id`, and that id stays reserved: a lower-priority plugin of the same id
/// must not load in its place.
#[test]
fn a_manifest_rejected_by_the_yaml_parser_still_reserves_its_single_id() {
    let dir = tempfile::TempDir::new().expect("temp");
    let cli_bad = write_plugin(
        dir.path(),
        "ws",
        "pi",
        "id: acp:pi\ntransport: acp-stdio\ncommand: pi\ncommand: another-pi\n",
    );
    let user_pi = write_plugin(
        dir.path(),
        "user/plugins",
        "pi",
        "id: acp:pi\ntransport: acp-stdio\ncommand: pi\n",
    );
    let user = dir.path().join("user/plugins");
    let mut discovery = discovery(Some(&user));
    discovery.cli_enabled.push(cli_bad.clone());
    let loaded = load(&discovery);
    let rejected = row(&loaded, &cli_bad);
    assert_eq!(rejected.result, PluginLoadResult::Quarantined);
    assert_eq!(rejected.harness_id, "acp:pi");
    assert!(
        loaded.list().is_empty(),
        "no plugin may answer for `acp:pi`"
    );
    let loser = row(&loaded, &user_pi);
    assert_eq!(loser.result, PluginLoadResult::Quarantined);
    assert!(loser.reason.contains("rejected"), "{}", loser.reason);
}

/// Post-merge review P2: when a rejected manifest declares the same `id` more than once, or
/// more than one distinct id, the claim is ambiguous and nothing is reserved.
#[test]
fn a_manifest_with_ambiguous_ids_claims_nothing() {
    let dir = tempfile::TempDir::new().expect("temp");
    let cli_bad = write_plugin(
        dir.path(),
        "ws",
        "pi",
        "id: acp:pi\nid: acp:other\ntransport: acp-stdio\ncommand: pi\ncommand: x\n",
    );
    let user_pi = write_plugin(
        dir.path(),
        "user/plugins",
        "pi",
        "id: acp:pi\ntransport: acp-stdio\ncommand: pi\n",
    );
    let user = dir.path().join("user/plugins");
    let mut discovery = discovery(Some(&user));
    discovery.cli_enabled.push(cli_bad.clone());
    let loaded = load(&discovery);
    let rejected = row(&loaded, &cli_bad);
    assert_eq!(rejected.result, PluginLoadResult::Quarantined);
    assert_eq!(row(&loaded, &user_pi).result, PluginLoadResult::Loaded);
}

/// Review follow-up (review-prs round): the invariant above also holds when the identity-less
/// manifest declares aliases. Only the `id` makes a rejected manifest a claimant; without it
/// the aliases claim nothing, so a broken manifest cannot quarantine an unrelated plugin.
#[test]
fn rejected_manifest_without_id_reserves_nothing_even_with_aliases() {
    let dir = tempfile::TempDir::new().expect("temp");
    let cli_bad = write_plugin(
        dir.path(),
        "ws",
        "pi",
        "transport: acp-stdio\ncommand: pi\naliases: [\"pi\"]\n",
    );
    let user_pi = write_plugin(
        dir.path(),
        "user/plugins",
        "pi",
        "id: acp:pi\ntransport: acp-stdio\ncommand: pi\naliases: [\"pi\"]\n",
    );
    let user = dir.path().join("user/plugins");
    let mut discovery = discovery(Some(&user));
    discovery.cli_enabled.push(cli_bad.clone());
    let loaded = load(&discovery);
    let bad = row(&loaded, &cli_bad);
    assert_eq!(bad.result, PluginLoadResult::Quarantined);
    assert_eq!(bad.harness_id, "<unreadable>");
    let good = row(&loaded, &user_pi);
    assert_eq!(good.result, PluginLoadResult::Loaded, "{}", good.reason);
    assert!(matches!(
        resolve("pi", &loaded.list()),
        Resolution::Resolved(_)
    ));
}

/// (a) + (b): a good user-level plugin is loaded; a bad one next to it is quarantined and the
/// good one is unaffected.
#[test]
fn b06_a_b_user_level_good_and_bad_plugins() {
    let dir = tempfile::TempDir::new().expect("temp");
    let user = dir.path().join("user/plugins");
    let good = write_plugin(dir.path(), "user/plugins", "pi", GOOD_MANIFEST);
    let bad = write_plugin(
        dir.path(),
        "user/plugins",
        "broken",
        "id: acp:broken\ntransport: acp-stdio\ncommand: \"\"\n",
    );
    let loaded = load(&discovery(Some(&user)));
    assert_eq!(loaded.list().len(), 1);
    assert_eq!(loaded.list()[0].id, "acp:pi");
    assert_eq!(loaded.list()[0].aliases, vec!["pi".to_string()]);
    assert_eq!(
        loaded.list()[0].env_allowlist,
        vec!["PI_CONFIG_DIR".to_string()]
    );
    let good_row = row(&loaded, &good);
    assert_eq!(good_row.result, PluginLoadResult::Loaded);
    assert_eq!(good_row.enabled_by, PluginEnablement::UserLevelDefault);
    assert_eq!(good_row.harness_id, "acp:pi");
    let bad_row = row(&loaded, &bad);
    assert_eq!(bad_row.result, PluginLoadResult::Quarantined);
    assert!(bad_row.reason.contains("command"), "{}", bad_row.reason);
    // (a) is unaffected: the bad plugin did not remove or alter the good one.
    assert!(matches!(
        resolve("pi", &loaded.list()),
        Resolution::Resolved(_)
    ));
}

/// (c1): the same harness id in the workspace dir, not enabled -> not even parsed.
#[test]
fn b06_c1_workspace_plugin_not_enabled_is_not_parsed() {
    let dir = tempfile::TempDir::new().expect("temp");
    let user = dir.path().join("user/plugins");
    write_plugin(dir.path(), "user/plugins", "pi", GOOD_MANIFEST);
    let ws = write_plugin(dir.path(), "agent/.octog/plugins", "pi", GOOD_MANIFEST);
    let loaded = load(&discovery(Some(&user)));
    assert_eq!(loaded.list().len(), 1);
    assert!(
        loaded.audit.iter().all(|r| Path::new(&r.source_path) != ws),
        "an unenabled workspace plugin must not appear in the audit"
    );
    assert_eq!(loaded.audit.len(), 1);
}

/// (c2): enabled by the CLI argument -> loaded, audited as `cli-argument`.
#[test]
fn b06_c2_workspace_plugin_enabled_by_cli_argument() {
    let dir = tempfile::TempDir::new().expect("temp");
    let ws = write_plugin(dir.path(), "agent/.octog/plugins", "pi", GOOD_MANIFEST);
    let mut discovery = discovery(None);
    discovery.cli_enabled.push(ws.clone());
    let loaded = load(&discovery);
    assert_eq!(loaded.list().len(), 1);
    let r = row(&loaded, &ws);
    assert_eq!(r.result, PluginLoadResult::Loaded);
    // Path as configured, not resolved: the temp dir is not canonicalised.
    assert_eq!(r.source_path, ws.display().to_string());
}

/// (c3): enabled by the operator allowlist key -> loaded, audited as `allowlist-key`.
#[test]
fn b06_c3_workspace_plugin_enabled_by_allowlist_key() {
    let dir = tempfile::TempDir::new().expect("temp");
    let ws = write_plugin(dir.path(), "agent/.octog/plugins", "pi", GOOD_MANIFEST);
    let mut discovery = discovery(None);
    discovery.allowlisted.push(ws.clone());
    let loaded = load(&discovery);
    assert_eq!(loaded.list().len(), 1);
    assert_eq!(row(&loaded, &ws).enabled_by, PluginEnablement::AllowlistKey);
}

/// (d): id collision between a user-level plugin and an *enabled* workspace plugin -> source
/// priority decides; the loser is not loaded and the conflict is audited with both paths.
#[test]
fn b06_d_source_priority_and_conflict_audit() {
    let dir = tempfile::TempDir::new().expect("temp");
    let user = dir.path().join("user/plugins");
    let user_pi = write_plugin(dir.path(), "user/plugins", "pi", GOOD_MANIFEST);
    let ws_pi = write_plugin(dir.path(), "agent/.octog/plugins", "pi", GOOD_MANIFEST);

    // Enabled by the allowlist key (priority 2): it wins over the user-level default (3), and
    // the loser is audited with both paths.
    let mut by_allowlist = discovery(Some(&user));
    by_allowlist.allowlisted.push(ws_pi.clone());
    let loaded = load(&by_allowlist);
    assert_eq!(loaded.list().len(), 1);
    assert_eq!(row(&loaded, &ws_pi).result, PluginLoadResult::Loaded);
    let loser = row(&loaded, &user_pi);
    assert_eq!(loser.result, PluginLoadResult::Quarantined);
    assert!(loser.reason.contains(&ws_pi.display().to_string()));
    assert!(loser.reason.contains("allowlist-key"));

    // A workspace plugin never wins over a user-level plugin *unless* enabled by (1) or (2);
    // the CLI argument (priority 1) does win over the user-level default (priority 3).
    let mut by_cli = discovery(Some(&user));
    by_cli.cli_enabled.push(ws_pi.clone());
    let loaded = load(&by_cli);
    assert_eq!(loaded.list().len(), 1);
    assert_eq!(row(&loaded, &ws_pi).result, PluginLoadResult::Loaded);
    assert_eq!(row(&loaded, &user_pi).result, PluginLoadResult::Quarantined);
}

/// (e): the same harness id enabled by both the CLI argument and the allowlist key -> the CLI
/// argument wins and is audited.
#[test]
fn b06_e_cli_argument_wins_over_allowlist_key() {
    let dir = tempfile::TempDir::new().expect("temp");
    let a = write_plugin(dir.path(), "agent/.octog/plugins", "pi-a", GOOD_MANIFEST);
    let b = write_plugin(dir.path(), "agent/.octog/plugins", "pi-b", GOOD_MANIFEST);
    let mut discovery = discovery(None);
    discovery.cli_enabled.push(a.clone());
    discovery.allowlisted.push(b.clone());
    let loaded = load(&discovery);
    assert_eq!(loaded.list().len(), 1);
    assert_eq!(row(&loaded, &a).result, PluginLoadResult::Loaded);
    assert_eq!(row(&loaded, &a).enabled_by, PluginEnablement::CliArgument);
    assert_eq!(row(&loaded, &b).result, PluginLoadResult::Quarantined);
    assert!(row(&loaded, &b).reason.contains("cli-argument"));
    // Readiness sees the winning source only.
    assert_eq!(
        loaded.descriptors.keys().collect::<Vec<_>>(),
        vec!["acp:pi"]
    );
}

/// A plugin may not declare an MCP transport or servers (RFC 0006 D0 / §1.4).
#[test]
fn plugin_manifest_rejects_mcp_and_non_acp_transport() {
    let dir = tempfile::TempDir::new().expect("temp");
    let mcp = write_plugin(
        dir.path(),
        "user/plugins",
        "mcp",
        "id: acp:x\ntransport: acp-stdio\ncommand: x\nmcp: [{name: fs}]\n",
    );
    let transport = write_plugin(
        dir.path(),
        "user/plugins",
        "ws",
        "id: acp:y\ntransport: websocket\ncommand: y\n",
    );
    let user = dir.path().join("user/plugins");
    let loaded = load(&discovery(Some(&user)));
    assert!(loaded.list().is_empty());
    assert!(
        row(&loaded, &mcp)
            .reason
            .contains("not allowed in a harness plugin manifest"),
        "{}",
        row(&loaded, &mcp).reason
    );
    assert!(row(&loaded, &mcp).reason.contains("ACP launcher only"));
    assert!(row(&loaded, &transport).reason.contains("transport"));
}

/// An enabled workspace plugin that is *also* bad is quarantined like any other: a higher-priority
/// source is not a trust upgrade (RFC 0006 §2.6 item 3).
#[test]
fn enabled_workspace_plugin_still_goes_through_validation() {
    let dir = tempfile::TempDir::new().expect("temp");
    let ws = write_plugin(
        dir.path(),
        "agent/.octog/plugins",
        "pi",
        "id: acp:pi\ntransport: acp-stdio\ncommand: pi\nyolo: true\n",
    );
    let mut discovery = discovery(None);
    discovery.cli_enabled.push(ws.clone());
    let loaded = load(&discovery);
    assert!(loaded.list().is_empty());
    assert_eq!(row(&loaded, &ws).result, PluginLoadResult::Quarantined);
    assert!(row(&loaded, &ws).reason.contains("yolo"));
}

/// Review: the audit is emitted in source-priority order (CLI argument, allowlist key,
/// user-level default), matching the order in which load() decided, and stable within one
/// priority.
#[test]
fn audit_rows_are_in_source_priority_order() {
    let dir = tempfile::TempDir::new().expect("temp");
    let manifest = |id: &str| {
        format!("id: acp:{id}\ntransport: acp-stdio\ncommand: {id}\naliases: [\"{id}\"]\n")
    };
    let cli = write_plugin(dir.path(), "ws", "cli", &manifest("cli"));
    let allowed = write_plugin(dir.path(), "ws", "allowed", &manifest("allowed"));
    let user_a = write_plugin(dir.path(), "user/plugins", "a", &manifest("ua"));
    let user_b = write_plugin(dir.path(), "user/plugins", "b", &manifest("ub"));
    let user = dir.path().join("user/plugins");
    let mut discovery = discovery(Some(&user));
    discovery.allowlisted.push(allowed.clone());
    discovery.cli_enabled.push(cli.clone());
    let loaded = load(&discovery);
    assert_eq!(loaded.list().len(), 4);
    let order: Vec<&str> = loaded.audit.iter().map(|r| r.enabled_by.as_str()).collect();
    assert_eq!(
        order,
        vec![
            "cli-argument",
            "allowlist-key",
            "user-level-default",
            "user-level-default"
        ]
    );
    assert_eq!(loaded.audit[0].source_path, cli.display().to_string());
    assert_eq!(loaded.audit[1].source_path, allowed.display().to_string());
    // User-level rows keep directory (sorted) order.
    assert_eq!(loaded.audit[2].source_path, user_a.display().to_string());
    assert_eq!(loaded.audit[3].source_path, user_b.display().to_string());
}

/// Review P3: a blank alias would make `resolve("")` succeed and a blank env name would reach the
/// child allowlist; both are rejected at manifest validation, and the empty name resolves to
/// nothing either way.
#[test]
fn blank_aliases_and_env_names_are_rejected() {
    use octog::adapters::engines::acp::plugin::parse_manifest_str;
    let dir = tempfile::TempDir::new().expect("temp");
    let empty_alias = write_plugin(
        dir.path(),
        "user/plugins",
        "a",
        "id: acp:a\ntransport: acp-stdio\ncommand: a\naliases: [\"\", \"x\"]\n",
    );
    let blank_alias = write_plugin(
        dir.path(),
        "user/plugins",
        "b",
        "id: acp:b\ntransport: acp-stdio\ncommand: b\naliases: [\"  \"]\n",
    );
    let id_alias = write_plugin(
        dir.path(),
        "user/plugins",
        "d",
        "id: acp:d\ntransport: acp-stdio\ncommand: d\naliases: [\"acp:d\"]\n",
    );
    let blank_env = write_plugin(
        dir.path(),
        "user/plugins",
        "c",
        "id: acp:c\ntransport: acp-stdio\ncommand: c\nenv: [\"\"]\n",
    );
    let user = dir.path().join("user/plugins");
    let loaded = load(&discovery(Some(&user)));
    assert!(loaded.list().is_empty());
    for path in [&empty_alias, &blank_alias, &blank_env, &id_alias] {
        assert_eq!(
            row(&loaded, path).result,
            PluginLoadResult::Quarantined,
            "{path:?}"
        );
    }
    assert!(row(&loaded, &empty_alias).reason.contains("aliases"));
    assert!(row(&loaded, &blank_env).reason.contains("env"));
    assert!(row(&loaded, &id_alias).reason.contains("repeat the id"));
    assert!(matches!(
        resolve("", &loaded.list()),
        Resolution::Unresolved(_)
    ));
    // The fail-closed YAML path is shared, so a parse-level rejection is also observable.
    assert!(
        parse_manifest_str(
            "id: acp:a\ntransport: acp-stdio\ncommand: a\naliases: [\"\"]\n",
            "x"
        )
        .is_ok()
    );
}
