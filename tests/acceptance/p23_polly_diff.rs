// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! D-T1 (RFC 0006 §§2.7–2.8). Run from the octog root with a separate upstream checkout
//! at 176d324ae36dfc3528a06120aefcf5c8c536b19e with LF endings. On Windows use .exe for both binaries.
//! cargo build --locked --bin octog
//! rustc --edition=2024 -D warnings tests/acceptance/p23_polly_diff.rs -o target/p23_polly_diff
//! target/p23_polly_diff <upstream-root> target/debug/octog
//! rustc --edition=2024 -D warnings --test tests/acceptance/p23_polly_diff.rs -o target/p23_polly_tests
//! target/p23_polly_tests
//!
//! This local acceptance script reads the upstream Git objects without fetching or running
//! upstream code. The checkout must contain the same bytes as the pinned objects.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::Command;

const PIN: &str = "176d324ae36dfc3528a06120aefcf5c8c536b19e";
const POLLY: &str = "examples/polly";

fn command(program: impl AsRef<OsStr>) -> Command {
    let mut child = Command::new(program);
    child.env_clear();
    for key in ["PATH", "SystemRoot", "TEMP", "TMP"] {
        if let Some(value) = env::var_os(key) {
            child.env(key, value);
        }
    }
    child
}

fn git(repo: &Path, args: &[&str]) -> Vec<u8> {
    let output = command("git")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .arg("--no-replace-objects")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("start git");
    assert!(
        output.status.success(),
        "cannot read pinned upstream objects"
    );
    output.stdout
}

fn files(root: &Path) -> BTreeSet<String> {
    let mut result = BTreeSet::new();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        assert!(
            dir.symlink_metadata().unwrap().is_dir(),
            "expected a directory"
        );
        let mut entries = dir.read_dir().unwrap().peekable();
        assert!(
            entries.peek().is_some(),
            "unexpected empty directory {}",
            dir.strip_prefix(root).unwrap().display()
        );
        for entry in entries {
            let entry = entry.unwrap();
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                pending.push(path);
            } else {
                assert!(
                    kind.is_file(),
                    "unexpected link or special file {}",
                    relative.display()
                );
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    assert_eq!(
                        entry.metadata().unwrap().permissions().mode() & 0o100,
                        0,
                        "unexpected executable {}",
                        relative.display()
                    );
                }
                let name = relative.to_str().unwrap();
                result.insert(name.replace(std::path::MAIN_SEPARATOR, "/"));
            }
        }
    }
    result
}

// These edits apply only to the pinned source. Never strip keys from the candidate:
// a change to a prompt, an argument, a comment or even whitespace must be visible.
fn expected_yaml(source: &str) -> String {
    let (body, policies) = source.rsplit_once("\n  policies:\n").expect("policy block");
    let mut yaml = body.to_owned();

    // Retain the exact wording of the local comments on spawn and os_env.
    if let Some(start) = yaml.find("# child sessions it defines itself:") {
        let end = yaml.find("\nspawn: true").unwrap();
        yaml.replace_range(
            start..end,
            concat!(
                "# child sessions: spawn: true registers sys_session_create, so it can launch an\n",
                "# existing agent by id (octog: custom config_path sub-agents are rejected)."
            ),
        );
        let start = yaml.find("# polly runs unsandboxed:").unwrap();
        let end = yaml.find("\nos_env:").unwrap();
        yaml.replace_range(
            start..end,
            concat!(
                "# polly only orchestrates (git, registry, gates) and dispatches sub-agents; the\n",
                "# coding sub-agents run in their own worktrees (octog: os_env keeps only cwd)."
            ),
        );
        let start = yaml.find("# Generic shell terminals").unwrap();
        let end = yaml.find("\ntools:").unwrap();
        assert!(yaml[start..end].contains("\nterminals:\n"));
        yaml.replace_range(start..=end, "");
    }

    // Remove the worker's executor override and its adjacent explanatory comments.
    if let Some(start) = yaml.find("# DENYs the catastrophic set. Opt out") {
        let end = yaml.find("\nexecutor:").unwrap();
        yaml.replace_range(start..=end, "");
    }
    for key in ["    yolo: true\n", "    permission_mode: auto\n"] {
        if let Some(at) = yaml.find(key) {
            let mut start = at;
            for line in yaml[..at].split_inclusive('\n').rev() {
                if !line.starts_with("    #") {
                    break;
                }
                start -= line.len();
            }
            yaml.replace_range(start..at + key.len(), "");
        }
    }
    yaml = yaml.replace(
        "\nos_env:\n  type: caller_process\n  cwd: .\n  sandbox:\n    type: none",
        "\nos_env:\n  cwd: .",
    );

    // Unwrap the named policies without changing any argument or its value.
    yaml.push_str("\n  policies:\n");
    for line in policies.lines() {
        let mapped = match line {
            "      type: function" | "      on: [tool_call]" | "      function:" => continue,
            s if s.starts_with("        path: ") => continue,
            "    headless_subagent_purpose_guard:" => "    purpose_guard:",
            s if s.starts_with("        ") => &s[2..],
            _ => line,
        };
        yaml.push_str(mapped);
        yaml.push('\n');
    }
    yaml
}

// RFC 0006 §2.7 and octog/octog#72 (667b806). One-based inclusive lines in
// the pinned skills and in the root after expected_yaml, before any roster edits.
// Keep the literal replacement text here, independent of the candidate tree.
fn with_roster(path: &str, source: &str, [first, second]: [&str; 2]) -> String {
    let edits: &[(usize, usize, &str)] = match path {
        "config.yaml" => &[
            (
                14,
                14,
                r#"# {first} / {second} sub-agents, doing only non-code authoring (docs /"#,
            ),
            (
                27,
                27,
                r#"    # strands the {second} sub-agent. Route the brain instead."#,
            ),
            (
                50,
                53,
                r#"  You have exactly TWO sub-agents, both real CLI coding harnesses that run in
  their own terminal — the human can open either in the UI's Subagents panel
  and watch or TAKE OVER:"#,
            ),
            (56, 62, ""),
            (
                64,
                65,
                r#"  Use both vendors for cross-vendor review: either implementer's diff can be
  judged by the other vendor. Route to whichever workers the preflight finds."#,
            ),
            (
                70,
                73,
                r#"  Map workers to readiness keys as follows: `{first}` -> `claude-native`,
  and `{second}` -> `{second}-native`. A worker is AVAILABLE only"#,
            ),
            (
                79,
                79,
                r#"  `sys_os_shell("command -v claude {second} || true")`"#,
            ),
            (
                115,
                115,
                r#"  Delegate ALL coding work through these two via `sys_session_send`, each"#,
            ),
            (
                125,
                125,
                r#"    Bad titles are `{first}`, `claude-code`, `{second}`, `worker`, and"#,
            ),
            (
                143,
                145,
                r#"  condition. Do not use child goal mode for `review`, `explore`, or `search`.
  Goal mode is expressed in the input command — do not invent a
  `sys_session_send` goal parameter."#,
            ),
            (
                170,
                179,
                r#"  "launch agents", "use claude code", or "use {second}", that is a literal
  instruction to dispatch them. `{first}` and `{second}` are the primary
  implementers — pick per task: `{first}` for multi-file / refactor /
  test-writing work, and `{second}` for narrow, well-scoped changes. Route
  `review` / `explore` / `search` tasks across the two vendors when a second
  perspective, a specific model, or cross-vendor verification is wanted."#,
            ),
            (
                182,
                183,
                r#"  vendor than the implementer — `{first}`'s PR is reviewed by `{second}`, and
  vice versa. Give the"#,
            ),
            (224, 224, r#"  `{first}` / `{second}`."#),
            (
                284,
                288,
                r#"    with a cancelled inbox item; `{second}` cancellation is currently best-effort;
    do not assume the worker is gone unless the tool result or inbox confirms it."#,
            ),
            (
                312,
                314,
                r#"  # Coding sub-agents — see agents/<dir>/. {first} and {second} are real CLI
  # coding harnesses. Each implements, reviews (cross-vendor), and explores."#,
            ),
            (318, 322, ""),
        ],
        "skills/cross-review/SKILL.md" => &[
            (
                29,
                32,
                r#"3. Dispatch the OTHER-vendor sub-agent as reviewer: use `{second}` when the
   implementer is `{first}`, and `{first}` when the implementer is
   `{second}`. Use a"#,
            ),
            (
                34,
                34,
                r#"   `sys_session_send(agent="{first}"|"{second}", title="review-<task_slug>","#,
            ),
            (
                72,
                72,
                r#"- Review is a coding sub-agent (`{first}` or `{second}`) dispatched with"#,
            ),
        ],
        "skills/fanout/SKILL.md" => &[
            (
                17,
                17,
                r#"   `sys_session_send(agent="{first}"|"{second}", title="<task_slug>","#,
            ),
            (
                29,
                29,
                r#"   Do not use child goal mode for non-implementation purposes."#,
            ),
        ],
        "skills/investigate/SKILL.md" => &[
            (
                15,
                16,
                r#"2. Dispatch each task to `{first}` or `{second}`:
   `sys_session_send(agent="{first}"|"{second}","#,
            ),
            (
                20,
                21,
                r#"   when the task is primarily external/document search. Use the other vendor
   when a second lens or cross-vendor check is wanted. Any worker takes an optional"#,
            ),
        ],
        _ => panic!("unexpected roster file {path}"),
    };
    let lines: Vec<_> = source.split_inclusive('\n').collect();
    let mut result = String::new();
    let mut cursor = 0;
    for &(start, end, replacement) in edits {
        result.extend(lines[cursor..start - 1].iter().copied());
        if !replacement.is_empty() {
            result.push_str(
                &replacement
                    .replace("{first}", first)
                    .replace("{second}", second),
            );
            result.push('\n');
        }
        cursor = end;
    }
    result.extend(lines[cursor..].iter().copied());
    result
}

fn check_inventory(which: &str, actual: &BTreeSet<String>, expected: &BTreeSet<String>) {
    if let Some(path) = expected.difference(actual).next() {
        panic!("missing {which} file {path}");
    }
    if let Some(path) = actual.difference(expected).next() {
        panic!("unexpected {which} file {path}");
    }
}

fn check_bytes(path: &str, actual: &[u8], expected: &[u8], problem: &str) {
    if actual != expected {
        let offset = actual
            .iter()
            .zip(expected)
            .take_while(|(a, b)| a == b)
            .count();
        let line = 1 + actual[..offset].iter().filter(|&&b| b == b'\n').count();
        panic!("{problem} in {path} at line {line}");
    }
}

fn expected_files(repo: &Path) -> BTreeMap<String, String> {
    let upstream = repo.join(POLLY);
    let tree = git(
        repo,
        &["ls-tree", "-r", "--name-only", &format!("{PIN}:{POLLY}")],
    );
    let pinned: BTreeSet<_> = String::from_utf8(tree)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    check_inventory("upstream", &files(&upstream), &pinned);

    // Check all eleven blobs, including the workers omitted from octog.
    let mut expected = BTreeMap::new();
    for path in pinned {
        let blob = git(
            repo,
            &["cat-file", "blob", &format!("{PIN}:{POLLY}/{path}")],
        );
        check_bytes(
            &path,
            &fs::read(upstream.join(&path)).unwrap(),
            &blob,
            "upstream drift",
        );
        expected.insert(path, String::from_utf8(blob).unwrap());
    }
    for worker in ["agy", "cursor", "hermes", "opencode", "pi"] {
        expected
            .remove(&format!("agents/{worker}/config.yaml"))
            .expect("pinned worker");
    }

    // The sorted, retained upstream paths determine both worker IDs.
    let workers: Vec<_> = expected
        .keys()
        .filter_map(|p| {
            p.strip_prefix("agents/")?
                .strip_suffix("/config.yaml")
                .map(str::to_owned)
        })
        .collect();
    let [first, second] = workers.as_slice() else {
        panic!("expected two pinned workers")
    };
    for (path, source) in &mut expected {
        if path.ends_with("config.yaml") {
            *source = expected_yaml(source);
        }
        if !path.starts_with("agents/") {
            *source = with_roster(path, source, [first, second]);
        }
    }
    expected
}

fn references_pin(readme: &str) -> bool {
    let label = format!("`{PIN}`,");
    let source = format!("Upstream: https://github.com/omnigent-ai/omnigent/tree/{PIN}/{POLLY}");
    let mut lines = readme.lines().map(str::trim);
    let mut sources = lines.clone().filter(|line| line.starts_with("Upstream:"));
    sources.next() == Some(source.as_str())
        && sources.next().is_none()
        && lines.any(|line| line.ends_with(" at commit"))
        && lines.next().is_some_and(|line| line.starts_with(&label))
        && lines.find(|line| !line.is_empty()) == Some(source.as_str())
}

fn valid_summary(stdout: &str) -> bool {
    stdout
        .lines()
        .filter(|line| line.starts_with("Validation passed:"))
        .eq(["Validation passed: 3 YAML files, 3 SKILL.md files."])
}

#[test]
fn validation_requires_one_current_summary() {
    let current = "Validation passed: 3 YAML files, 3 SKILL.md files.";
    let stale = "Validation passed: 8 YAML files, 3 SKILL.md files.";
    assert!(valid_summary(&format!("Peers: 2\n{current}\n")));
    assert!(!valid_summary(stale));
    assert!(!valid_summary(&format!("{stale}\n{current}")));
}

#[test]
fn stale_upstream_link_cannot_hide_behind_the_correct_commit() {
    let readme = fs::read_to_string(Path::new(POLLY).join("README.md")).unwrap();
    assert!(references_pin(&readme));
    let stale_link = readme.replace(&format!("/tree/{PIN}/"), "/tree/main/");
    assert!(!references_pin(&stale_link));
    let stale_label = readme.replace(&format!("`{PIN}`"), "`main`");
    assert!(!references_pin(&stale_label));
    let other_directory = readme.replace(
        &format!("/{PIN}/{POLLY}"),
        &format!("/{PIN}/{POLLY}-backup"),
    );
    assert!(!references_pin(&other_directory));
}

#[test]
fn an_unrelated_link_cannot_repair_a_stale_upstream_line() {
    let readme = fs::read_to_string(Path::new(POLLY).join("README.md")).unwrap();
    let link = format!("https://github.com/omnigent-ai/omnigent/tree/{PIN}/{POLLY}");
    let stale = readme.replace(&link, "https://example.org/stale");
    assert!(!references_pin(&format!("{stale}\n{link}\n")));
}

#[test]
fn conflicting_upstream_lines_are_rejected() {
    let readme = fs::read_to_string(Path::new(POLLY).join("README.md")).unwrap();
    assert!(!references_pin(&format!(
        "{readme}\nUpstream: https://example.org/stale\n"
    )));
}

fn main() {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [repo, binary] = args.as_slice() else {
        panic!("usage: p23_polly_diff <upstream-root> <octog-binary>");
    };
    let repo = Path::new(repo);
    let upstream = repo.join(POLLY);
    let local = Path::new(POLLY);
    let expected = expected_files(repo);
    let mut actual = files(local);
    assert!(actual.remove("README.md"), "missing local file README.md");
    check_inventory("local", &actual, &expected.keys().cloned().collect());
    assert!(
        references_pin(&fs::read_to_string(local.join("README.md")).unwrap()),
        "README.md must identify the pinned commit and a unique Upstream link"
    );
    for (path, contents) in &expected {
        check_bytes(
            path,
            &fs::read(local.join(path)).unwrap(),
            contents.as_bytes(),
            "unapproved difference",
        );
    }
    let yaml = actual.iter().filter(|p| p.ends_with("config.yaml")).count();
    let skills = actual.iter().filter(|p| p.ends_with("/SKILL.md")).count();
    assert_eq!((yaml, skills), (3, 3));
    let diff = command("git")
        .env("GIT_ALLOW_PROTOCOL", "")
        .args([
            "diff",
            "--no-index",
            "--no-ext-diff",
            "--no-textconv",
            "--shortstat",
        ])
        .arg(upstream)
        .arg(local)
        .status()
        .expect("run git diff");
    assert_eq!(
        diff.code(),
        Some(1),
        "expected the reviewed fixture differences"
    );

    let validation = command(binary)
        .args(["agents", "validate", POLLY])
        .output()
        .expect("run octog");
    assert!(validation.status.success(), "octog agents validate failed");
    let stdout = String::from_utf8(validation.stdout).unwrap();
    assert!(
        valid_summary(&stdout),
        "unexpected validation counts for {POLLY}"
    );
    println!(
        "D-T1 PASS at {PIN}: 3 adapted YAML files, 3 roster-adjusted skills, 1 local README. Validation passed."
    );
}
