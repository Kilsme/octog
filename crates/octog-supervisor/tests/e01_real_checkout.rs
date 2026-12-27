// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! E-01 of RFC 0269 §12: the real sources, the real octog binary and the real rebuild.
//! Ignored by default because it builds octog twice (minutes); run with
//! `cargo test -p octog-supervisor -- --ignored e01`. On success the restarted octog process
//! is detached on purpose (that is what `run` does for a healthy child); the operator stops it
//! afterwards, as `RunOutcome` carries no pid by contract (RFC 0269 §9).

mod common;

use std::path::{Path, PathBuf};

use common::{Repo, free_port, parse, path, supervise};
use octog_supervisor::domain::decision::DEFAULT_CHILD_ENV;

fn source_checkout() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .expect("workspace root")
}

fn cargo_build(dir: &Path, commit: &str, target: &Path) {
    let status = std::process::Command::new("cargo")
        .args(["build", "--locked", "--target-dir"])
        .arg(target)
        .args(["-p", "octog"])
        .current_dir(dir)
        .env("OCTOG_COMMIT", commit)
        .env("SQLX_OFFLINE", "true")
        .status()
        .expect("cargo");
    assert!(status.success(), "cargo build at {commit}");
}

#[tokio::test]
#[ignore = "builds octog twice; the real end-to-end run of RFC 0269 E-01"]
async fn e01_real_checkout_end_to_end() {
    // Two disposable local clones of the real repository: `managed/octog` at HEAD (the
    // candidate C) is the managed checkout the supervisor may reset; `stable-src` at C^ (S)
    // only builds the binary that runs before the supervisor starts. The user's checkout is
    // read (cloned) and never written.
    let source = source_checkout();
    let candidate = common::head(&source);
    let stable = common::git(&source, &["rev-parse", "HEAD^"])
        .trim()
        .to_owned();
    assert!(
        stable.len() == 40 && stable != candidate,
        "the checkout needs a first parent"
    );
    let temp = tempfile::tempdir().expect("tempdir");
    let managed_root = temp.path().join("managed");
    let checkout = managed_root.join("octog");
    let stable_src = temp.path().join("stable-src");
    for to in [&checkout, &stable_src] {
        let output = std::process::Command::new("git")
            .args(["clone", "-q", "--no-hardlinks", &path(&source), &path(to)])
            .output()
            .expect("git clone");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    common::git(&checkout, &["checkout", "-q", "--detach", &candidate]);
    common::git(&stable_src, &["checkout", "-q", "--detach", &stable]);
    let target =
        std::env::var("CARGO_TARGET_DIR").map_or_else(|_| source.join("target"), PathBuf::from);
    let binary = target
        .join("debug")
        .join(format!("octog{}", std::env::consts::EXE_SUFFIX));
    cargo_build(&stable_src, &stable, &target);
    assert!(binary.exists(), "{}", binary.display());

    let data_dir = temp.path().join("data");
    let anchor = data_dir.join("supervisor").join("stable.json");
    std::fs::create_dir_all(anchor.parent().unwrap()).expect("dir");
    std::fs::write(
        &anchor,
        format!(
            "{{\"commit\":\"{stable}\",\"first_parent\":\"{candidate}\",\"recorded_at_millis\":1}}"
        ),
    )
    .expect("anchor");
    let port = free_port();
    let bind = format!("127.0.0.1:{port}");
    // The environment names `OPENAI_API_KEY` through `OCTOG_LLM_API_KEY_ENV`, so the child
    // allow-list must forward it besides the default names (RFC 0269 §4b).
    let mut child_env: Vec<&str> = DEFAULT_CHILD_ENV.to_vec();
    child_env.push("OPENAI_API_KEY");
    // The rebuild runs inside the managed checkout; `--target-dir` keeps the artifacts off the
    // checkout and on the host's target volume.
    let text = format!(
        concat!(
            "supervisor:\n",
            "  managed_root: '{managed_root}'\n",
            "  checkout: '{checkout}'\n",
            "  child_command: '{binary}'\n",
            "  bind: '{bind}'\n",
            "  child_env: '{child_env}'\n",
            "  rebuild_command: 'cargo build --locked --target-dir {target} -p octog'\n",
            "  rebuild_timeout_millis: 1800000\n",
            "  probe:\n",
            "    deadline_millis: 300000\n",
            "    interval_millis: 500\n",
            "    request_timeout_millis: 2000\n",
        ),
        managed_root = path(&managed_root),
        checkout = path(&checkout),
        binary = path(&binary),
        bind = bind,
        child_env = child_env.join(" "),
        target = path(&target),
    );
    let config = parse(&text);
    let repo = Repo::new();
    let mut env = repo.environment();
    env.insert("OCTOG_DATA_DIR".to_owned(), path(&data_dir));
    env.insert("OCTOG_SERVICE_BIND".to_owned(), bind.clone());
    let outcome = supervise(&config, &env).await;
    assert_eq!(outcome.exit_code, 0, "{:?}", outcome.diagnostics);
    assert_eq!(outcome.diagnostics.verdict, "Healthy");
    assert_eq!(
        outcome.diagnostics.counters.rollbacks, 1,
        "{:?}",
        outcome.diagnostics
    );
    assert_eq!(
        common::head(&checkout),
        stable,
        "the managed checkout was reset to S"
    );
    assert_eq!(
        common::head(&source),
        candidate,
        "the user's checkout is untouched"
    );
}
