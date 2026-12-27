// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Regression corpus for the architecture gate.
//!
//! Every directory under `tests/fixtures/` pairs an input tree (`tree/`) with the exact output
//! the gate must produce for it (`expected/`). Expectations are compared byte for byte: exit
//! code, stdout and stderr, with no normalisation and no wildcards.
//!
//! Two kinds of expectation live here, both recorded in `FIXTURES.md`:
//!
//! - oracle-derived: the output of the Python gate at `a94a097` for the same tree. These pin the
//!   behaviour that must not drift while the checker was rewritten in Rust;
//! - spec-derived: written from the message format and the rule in `docs/PROJECT_SPEC.md`, then
//!   confirmed against the implementation. These pin rules the Python gate never enforced (inline
//!   paths, `super` resolution, the composition-root restriction) and the two literal/comment
//!   defects it carried.
//!
//! A third kind pins rules the Python gate could not express at all (raw identifiers as path
//! segments, every product crate under `crates/` rather than only `octog`).
//!
//! A fourth kind pins defects this port introduced on its own, found in review: `super` resolved
//! against the file path instead of the enclosing inline `mod` block, `mod` inside a macro body
//! treated as a module at its definition site, and module names read as ASCII only.
//!
//! A fifth kind pins a rule the oracle had and the port dropped: a brace-grouped path such as
//! `crate::{adapters::storage}` is the same dependency as its flat spelling.
//!
//! These tests need no Python interpreter: the expectations are committed artefacts.

use std::path::{Path, PathBuf};
use std::process::Command;

use octog_archcheck::{Outcome, run};

/// Number of cases the corpus must contain. A shrunk corpus is a failure, not a smaller run.
const EXPECTED_CASES: usize = 74;

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
}

fn cases() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(fixtures_dir())
        .expect("fixtures directory is readable")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.join("tree").is_dir())
        .collect();
    dirs.sort();
    dirs
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| {
        panic!("cannot read {}: {error}", path.display());
    })
}

/// Compares one run against recorded expectations.
fn compare(
    outcome: &Outcome,
    expected_code: u8,
    expected_stdout: &str,
    expected_stderr: &str,
) -> Result<(), String> {
    if outcome.exit_code != expected_code {
        return Err(format!(
            "exit code: expected {expected_code}, got {}",
            outcome.exit_code
        ));
    }
    if outcome.stdout != expected_stdout {
        return Err(format!(
            "stdout differs:\n--- expected ---\n{expected_stdout}\n--- actual ---\n{}",
            outcome.stdout
        ));
    }
    if outcome.stderr != expected_stderr {
        return Err(format!(
            "stderr differs:\n--- expected ---\n{expected_stderr}\n--- actual ---\n{}",
            outcome.stderr
        ));
    }
    Ok(())
}

#[test]
fn every_fixture_matches_its_expected_output() {
    let cases = cases();
    assert_eq!(
        cases.len(),
        EXPECTED_CASES,
        "fixture corpus size changed; update FIXTURES.md as well"
    );

    for case in &cases {
        let name = case.file_name().unwrap().to_string_lossy().into_owned();
        let expected_dir = case.join("expected");
        let expected_code: u8 = read(&expected_dir.join("exit_code"))
            .trim()
            .parse()
            .unwrap_or_else(|error| panic!("{name}: invalid exit code in expectation: {error}"));

        let outcome = run(&case.join("tree"));
        compare(
            &outcome,
            expected_code,
            &read(&expected_dir.join("stdout")),
            &read(&expected_dir.join("stderr")),
        )
        .unwrap_or_else(|error| panic!("{name}: {error}"));
    }
}

/// Negative control for the comparator: a wrong exit code, stdout or stderr must be rejected.
#[test]
fn comparator_rejects_any_single_field_difference() {
    let expected = Outcome {
        exit_code: 0,
        stdout: "passed\n".to_string(),
        stderr: String::new(),
    };

    assert!(compare(&expected, 0, "passed\n", "").is_ok());
    assert!(compare(&expected, 1, "passed\n", "").is_err());
    assert!(compare(&expected, 0, "failed\n", "").is_err());
    assert!(compare(&expected, 0, "passed\n", "boom\n").is_err());
}

/// The real entry point: the binary, not just the library, must reproduce every expectation and
/// turn a violation into a non-zero exit code.
#[test]
fn binary_entry_point_matches_every_expectation() {
    let binary = env!("CARGO_BIN_EXE_octog-archcheck");

    for case in cases() {
        let name = case.file_name().unwrap().to_string_lossy().into_owned();
        let output = Command::new(binary)
            .arg("--root")
            .arg(case.join("tree"))
            .output()
            .expect("binary runs");

        let expected_dir = case.join("expected");
        let code = output
            .status
            .code()
            .expect("process exited normally")
            .to_string();
        assert_eq!(
            code,
            read(&expected_dir.join("exit_code")).trim(),
            "{name}: unexpected exit code"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            read(&expected_dir.join("stdout")),
            "{name}: binary stdout differs"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            read(&expected_dir.join("stderr")),
            "{name}: binary stderr differs"
        );
    }
}
