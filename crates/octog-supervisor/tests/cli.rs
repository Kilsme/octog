// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! B-07 of #278 and the D-02…D-03 configuration paths of the binary: usage, strict
//! configuration, preflight and the data-directory requirement, each exit `2` with a
//! diagnostics line that names keys only.

mod common;

use std::process::Command;

use common::{Repo, child_command, config_text, free_port, path, rebuild_command};

fn supervisor(args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_octog-supervisor"));
    command.args(args).env_clear();
    // Git must be resolvable on every platform: Win32 has no default search path when `PATH`
    // is absent, so the operator's `PATH` is forwarded like a real shell would.
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    // Winsock cannot initialise without `SystemRoot` (RFC 0269 amendment): the fake child
    // could not bind its port and would exit 4 before the probe.
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    for (name, value) in env {
        command.env(name, value);
    }
    let output = command.output().expect("run octog-supervisor");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn without_a_configured_run_it_prints_the_usage_and_exits_with_2() {
    for arguments in [
        &[][..],
        &["run"][..],
        &["--help"][..],
        &["--config", "missing.yaml"][..],
        &["run", "anchor", "--config", "x"][..],
    ] {
        let (code, stdout, stderr) = supervisor(arguments, &[]);
        assert_eq!(code, Some(2), "args: {arguments:?}");
        assert!(stderr.starts_with("usage: octog-supervisor"), "{stderr}");
        assert!(
            stderr.contains("run") && stderr.contains("anchor"),
            "{stderr}"
        );
        assert!(stdout.is_empty(), "the usage goes to stderr");
    }
}

#[test]
fn unreadable_or_invalid_config_exits_2_with_key_names_only() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = Repo::new();
    let port = free_port();
    let bind = format!("127.0.0.1:{port}");
    let data_dir = path(&repo.data_dir);
    let env = [("OCTOG_DATA_DIR", data_dir.as_str())];

    let (code, stdout, stderr) = supervisor(&["run", "--config", "missing.yaml"], &env);
    assert_eq!(code, Some(2));
    assert!(
        stdout.contains("\"config_error_keys\":[\"config\"]"),
        "{stdout}"
    );
    assert!(!stderr.contains(&data_dir), "{stderr}");

    let unknown = temp.path().join("unknown.conf");
    std::fs::write(
        &unknown,
        "supervisor:\n  managed_root: '/secret/value'\n  bogus_key: 'secret-value'\n",
    )
    .expect("config");
    let (code, stdout, _) = supervisor(&["run", "--config", &path(&unknown)], &env);
    assert_eq!(code, Some(2));
    assert!(
        stdout.contains("\"config_error_keys\":[\"bogus_key\"]"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("secret-value") && !stdout.contains("/secret/value"),
        "{stdout}"
    );

    // Neither channel echoes a forbidden `child_env` entry or a section header: both are free
    // text that may carry an assignment or a path. stderr names the variant only.
    let forbidden = temp.path().join("forbidden.conf");
    std::fs::write(
        &forbidden,
        format!(
            "supervisor:\n  managed_root: '{}'\n  checkout: '{}'\n\
             \x20 child_command: 'true'\n  child_env: 'OCTOG_SUPERVISOR_X=/private/key'\n",
            path(&repo.root),
            path(&repo.checkout)
        ),
    )
    .expect("config");
    let (code, stdout, stderr) = supervisor(&["run", "--config", &path(&forbidden)], &env);
    assert_eq!(code, Some(2));
    assert!(
        stdout.contains("\"config_error_keys\":[\"child_env\"]"),
        "{stdout}"
    );
    assert!(stderr.contains("ForbiddenEnvName"), "{stderr}");
    assert!(
        !stdout.contains("/private") && !stderr.contains("/private"),
        "stdout: {stdout} stderr: {stderr}"
    );
    assert!(
        !stdout.contains("OCTOG_SUPERVISOR_X") && !stderr.contains("OCTOG_SUPERVISOR_X"),
        "stdout: {stdout} stderr: {stderr}"
    );
    let section = temp.path().join("section.conf");
    std::fs::write(&section, "'/private/config': {}\n").expect("config");
    let (code, stdout, stderr) = supervisor(&["run", "--config", &path(&section)], &env);
    assert_eq!(code, Some(2));
    assert!(
        stdout.contains("\"config_error_keys\":[\"Redacted\"]"),
        "{stdout}"
    );
    assert!(stderr.contains("UnknownKey"), "{stderr}");
    assert!(!stdout.contains("/private") && !stderr.contains("/private"));

    let missing = temp.path().join("missing.conf");
    std::fs::write(
        &missing,
        format!(
            "supervisor:\n  managed_root: '{}'\n",
            path(&temp.path().join("secret/value"))
        ),
    )
    .expect("config");
    let (code, stdout, _) = supervisor(&["anchor", "--config", &path(&missing)], &env);
    assert_eq!(code, Some(2));
    assert!(
        stdout.contains("\"config_error_keys\":[\"checkout\"]"),
        "{stdout}"
    );

    // A valid file without `OCTOG_DATA_DIR`: the key is named, nothing else.
    let valid = temp.path().join("valid.conf");
    std::fs::write(
        &valid,
        config_text(
            &repo,
            &bind,
            &child_command("hang", "", &bind, ""),
            &rebuild_command(&temp.path().join("m")),
        ),
    )
    .expect("config");
    let (code, stdout, _) = supervisor(&["--config", &path(&valid), "run"], &[]);
    assert_eq!(code, Some(2));
    assert!(
        stdout.contains("\"config_error_keys\":[\"OCTOG_DATA_DIR\"]"),
        "{stdout}"
    );
}

#[test]
fn preflight_refuses_a_checkout_outside_the_managed_root_or_not_a_repository_root() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = Repo::new();
    let port = free_port();
    let bind = format!("127.0.0.1:{port}");
    let data_dir = path(&repo.data_dir);
    let env = [("OCTOG_DATA_DIR", data_dir.as_str())];
    let base = config_text(
        &repo,
        &bind,
        &child_command("hang", "", &bind, ""),
        &rebuild_command(&temp.path().join("m")),
    );

    // The checkout is a subdirectory of the repository: Git's top level is not the checkout.
    std::fs::create_dir_all(repo.checkout.join("sub")).expect("sub");
    let sub = base.replace(&path(&repo.checkout), &path(&repo.checkout.join("sub")));
    let file = temp.path().join("sub.conf");
    std::fs::write(&file, &sub).expect("config");
    let (code, stdout, _) = supervisor(&["run", "--config", &path(&file)], &env);
    assert_eq!(code, Some(2));
    assert!(
        stdout.contains("\"config_error_keys\":[\"checkout\"]"),
        "{stdout}"
    );
    assert!(!stdout.contains(&path(&repo.root)), "{stdout}");

    // The data directory lies outside the managed root but the checkout is swapped for it.
    let swapped = base.replace(&path(&repo.checkout), &path(&repo.data_dir));
    let file = temp.path().join("swapped.conf");
    std::fs::write(&file, &swapped).expect("config");
    let (code, stdout, _) = supervisor(&["anchor", "--config", &path(&file)], &env);
    assert_eq!(code, Some(2));
    assert!(
        stdout.contains("\"config_error_keys\":[\"checkout\"]"),
        "{stdout}"
    );
}
/// RFC 0269 §4b: `bind` must equal the `OCTOG_SERVICE_BIND` forwarded to the child, or the
/// Supervisor would probe one port while the child listens on another.
#[test]
fn a_forwarded_service_bind_that_differs_from_bind_exits_2_before_any_spawn() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = Repo::new();
    let configured = format!("127.0.0.1:{}", free_port());
    let text = config_text(
        &repo,
        &configured,
        &child_command("hang", "", &configured, ""),
        &rebuild_command(&temp.path().join("m")),
    );
    // No API-key selector is set in this environment, so no key variable may be listed.
    let text = text.replace(" OPENAI_API_KEY", "");
    let file = temp.path().join("bind.conf");
    std::fs::write(&file, &text).expect("config");
    let data_dir = path(&repo.data_dir);
    let forwarded = format!("127.0.0.1:{}", free_port());
    assert_ne!(configured, forwarded);
    let env = [
        ("OCTOG_DATA_DIR", data_dir.as_str()),
        ("OCTOG_SERVICE_BIND", forwarded.as_str()),
    ];
    let (code, stdout, stderr) = supervisor(&["run", "--config", &path(&file)], &env);
    assert_eq!(code, Some(2), "{stdout} {stderr}");
    assert!(
        stdout.contains("\"config_error_keys\":[\"bind\"]"),
        "{stdout} {stderr}"
    );
    assert!(
        !stdout.contains(&forwarded),
        "the value is not echoed: {stdout}"
    );

    // The same value passes the bind check (the child then hangs and is stopped by the probe
    // deadline).
    let env = [
        ("OCTOG_DATA_DIR", data_dir.as_str()),
        ("OCTOG_SERVICE_BIND", configured.as_str()),
    ];
    let (code, stdout, stderr) = supervisor(&["run", "--config", &path(&file)], &env);
    assert_eq!(code, Some(17), "{stdout} {stderr}");
}
