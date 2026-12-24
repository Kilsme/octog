// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! D-T1 (RFC 0006 §2.7). Run from the octog root with a separate upstream checkout
//! at 176d324ae36dfc3528a06120aefcf5c8c536b19e with LF endings. On Windows use .exe for both binaries.
//! cargo build --locked --bin octog
//! rustc --edition=2024 -D warnings tests/acceptance/p23_polly_diff.rs -o target/p23_polly_diff
//! target/p23_polly_diff <upstream-root> target/debug/octog
//! rustc --edition=2024 --test tests/acceptance/p23_polly_diff.rs -o target/p23_polly_tests
//! target/p23_polly_tests
//!
//! This local acceptance script reads the upstream Git objects without fetching or running
//! upstream code. The checkout must contain the same bytes as the pinned objects.

use std::collections::BTreeSet;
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
        for entry in dir.read_dir().unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                pending.push(path);
            } else {
                assert!(kind.is_file(), "unexpected link or special file");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    assert_eq!(
                        entry.metadata().unwrap().permissions().mode() & 0o100,
                        0,
                        "unexpected executable"
                    );
                }
                let name = path.strip_prefix(root).unwrap().to_str().unwrap();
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

fn references_pin(readme: &str) -> bool {
    let link = format!("https://github.com/omnigent-ai/omnigent/tree/{PIN}/{POLLY}");
    readme.contains(&format!("`{PIN}`")) && readme.split_whitespace().any(|word| word == link)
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

fn main() {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [repo, binary] = args.as_slice() else {
        panic!("usage: p23_polly_diff <upstream-root> <octog-binary>");
    };
    let repo = Path::new(repo);
    let upstream = repo.join(POLLY);
    let local = Path::new(POLLY);
    let tree = git(
        repo,
        &["ls-tree", "-r", "--name-only", &format!("{PIN}:{POLLY}")],
    );
    let pinned: BTreeSet<_> = String::from_utf8(tree)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(files(&upstream) == pinned, "upstream file list drifted");
    let mut actual = files(local);
    assert!(actual.remove("README.md"), "missing fixture metadata");
    assert!(actual == pinned, "unexpected or missing fixture files");
    assert!(
        references_pin(&fs::read_to_string(local.join("README.md")).unwrap()),
        "fixture metadata must identify the upstream commit"
    );

    let mut yaml = 0;
    let mut skills = 0;
    for path in &pinned {
        let blob = git(
            repo,
            &["cat-file", "blob", &format!("{PIN}:{POLLY}/{path}")],
        );
        assert!(
            fs::read(upstream.join(path)).unwrap() == blob,
            "upstream bytes drifted in {path}"
        );
        let expected = if path.ends_with("config.yaml") {
            yaml += 1;
            expected_yaml(std::str::from_utf8(&blob).unwrap()).into_bytes()
        } else {
            assert!(path.ends_with("/SKILL.md"));
            skills += 1;
            blob
        };
        let actual = fs::read(local.join(path)).unwrap();
        if actual != expected {
            let offset = actual
                .iter()
                .zip(&expected)
                .take_while(|(a, b)| a == b)
                .count();
            let line = 1 + actual[..offset].iter().filter(|&&b| b == b'\n').count();
            panic!("unapproved difference in {path} at line {line}");
        }
    }
    assert_eq!((yaml, skills), (8, 3));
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
        stdout
            .lines()
            .any(|s| s == "Validation passed: 8 YAML files, 3 SKILL.md files.")
    );
    println!(
        "D-T1 PASS at {PIN}: 8 adapted YAML files, 3 unchanged skills, 1 local README. Validation passed."
    );
}
