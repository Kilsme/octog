// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! The only file that names the concrete adapters: it parses the command line, reads the
//! configuration file, builds the real Ports and prints the sanitized diagnostics line.

use std::path::{Path, PathBuf};

use tokio_util::sync::CancellationToken;

use crate::adapters::anchor::FileAnchorStore;
use crate::adapters::clock::SystemClock;
use crate::adapters::git::CliGitCheckout;
use crate::adapters::probe::ReqwestProber;
use crate::adapters::process::TokioProcessRunner;
use crate::bootstrap::run::{self, RunOutcome};
use crate::contracts::ConfigError;
use crate::domain::config::parse_config_yaml;
use crate::domain::decision::{Diagnostics, SupervisorConfig};

/// Usage text; the two sub-commands of RFC 0269 §2 and §5.
pub const USAGE: &str = "usage: octog-supervisor <run | anchor> --config <file>\n\
                        \x20 run    start the managed child, probe it, and roll back at most once\n\
                        \x20 anchor probe the running service and write the stable anchor\n";

/// Exit code when the Supervisor's own infrastructure fails (no runtime, no HTTP client).
const EXIT_INTERNAL: u8 = 1;

/// The sub-command the arguments select.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `run --config <file>`.
    Run(PathBuf),
    /// `anchor --config <file>`.
    Anchor(PathBuf),
}

/// Parses `<run | anchor> --config <file>` in either order; `None` for anything else.
pub fn parse_command(arguments: &[String]) -> Option<Command> {
    let mut subcommand = None;
    let mut config = None;
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "run" | "anchor" if subcommand.is_none() => {
                subcommand = Some(arguments[index].as_str());
            }
            "--config" if config.is_none() && index + 1 < arguments.len() => {
                config = Some(PathBuf::from(&arguments[index + 1]));
                index += 1;
            }
            _ => return None,
        }
        index += 1;
    }
    let config = config?;
    match subcommand? {
        "run" => Some(Command::Run(config)),
        _ => Some(Command::Anchor(config)),
    }
}

/// Entry point of the binary; returns the process exit code.
pub fn cli(arguments: Vec<String>) -> u8 {
    let Some(command) = parse_command(&arguments) else {
        eprint!("{USAGE}");
        return run::EXIT_CONFIG_ERROR;
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => return EXIT_INTERNAL,
    };
    let environment = |name: &str| std::env::var(name).ok();
    runtime.block_on(execute(command, &environment))
}

/// Loads the configuration of one sub-command and runs it with the real adapters.
pub async fn execute(command: Command, env: &dyn Fn(&str) -> Option<String>) -> u8 {
    let path = match &command {
        Command::Run(path) | Command::Anchor(path) => path,
    };
    let config = match load_config(path, env) {
        Ok(config) => config,
        Err(error) => return report_config_error(&error),
    };
    let git = CliGitCheckout::new(config.checkout.clone());
    if let Err(error) = run::preflight(&config, &git) {
        return report_config_error(&error);
    }
    if matches!(command, Command::Run(_))
        && let Err(error) = run::check_child_bind(&config, env)
    {
        return report_config_error(&error);
    }
    let data_dir = match run::data_dir(env) {
        Ok(dir) => dir,
        Err(error) => return report_config_error(&error),
    };
    let prober = match ReqwestProber::new() {
        Ok(prober) => prober,
        Err(_) => {
            eprintln!("octog-supervisor: the HTTP client could not be built");
            return EXIT_INTERNAL;
        }
    };
    let anchor = FileAnchorStore::new(&data_dir);
    let clock = SystemClock;
    match command {
        Command::Anchor(_) => {
            let outcome = match run::anchor(&config, &prober, &git, &anchor, &clock).await {
                Ok(outcome) => outcome,
                Err(error) => return report_config_error(&error),
            };
            report(&outcome.diagnostics);
            outcome.exit_code
        }
        Command::Run(_) => {
            let cancel = CancellationToken::new();
            let signal = cancel.clone();
            tokio::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    signal.cancel();
                }
            });
            let outcome = run::run(
                &config,
                env,
                &TokioProcessRunner,
                &prober,
                &git,
                &anchor,
                &clock,
                &cancel,
            )
            .await;
            let RunOutcome {
                diagnostics,
                exit_code,
                ..
            } = outcome;
            report(&diagnostics);
            exit_code
        }
    }
}

/// Reads and parses the `supervisor` configuration file; a file that cannot be read or decoded is a
/// `ConfigError` naming the `config` key only.
pub fn load_config(
    path: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<SupervisorConfig, ConfigError> {
    let text = std::fs::read_to_string(path).map_err(|_| ConfigError::Invalid {
        key: "config".to_owned(),
        reason: "the configuration file cannot be read",
    })?;
    let pairs = parse_config_yaml(&text)?;
    SupervisorConfig::from_pairs_with(&pairs, home_directory(env).as_deref())
}

/// The user's home directory, which `managed_root` must not be.
fn home_directory(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    #[cfg(windows)]
    let name = "USERPROFILE";
    #[cfg(unix)]
    let name = "HOME";
    env(name).map(PathBuf::from)
}

fn report_config_error(error: &ConfigError) -> u8 {
    // The stderr channel gets the variant only: `Display` would echo a forbidden
    // `child_env` entry or a section header verbatim. Key names are in the diagnostics line.
    eprintln!(
        "octog-supervisor: the configuration is invalid ({})",
        error.kind()
    );
    report(&run::config_error_diagnostics(run::config_error_keys(
        error,
    )));
    run::EXIT_CONFIG_ERROR
}

/// Prints the one diagnostics line to stdout and emits the same content as a `tracing` event
/// (RFC 0269 §9); no subscriber is installed, so the event reaches whatever the host configures.
fn report(diagnostics: &Diagnostics) {
    let line = diagnostics.to_json_line();
    println!("{line}");
    tracing::info!(diagnostics = %line, "octog-supervisor finished");
}
