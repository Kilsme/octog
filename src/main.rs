// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Executable entry point for octog.
//!
//! Dispatches commands before service startup (spec §3.2 item 7). Only the no-argument
//! service path claims the data directory. Assembly lives in `bootstrap/composition_root.rs`.
//!
//! Exit codes are a contract of the Process Supervisor (RFC 0269 §4a): `2` configuration error,
//! `3` data-directory lease held by another instance, `4` listen address already in use, `1` any
//! other failure. The Supervisor classifies on the code alone and never parses stderr.

#![forbid(unsafe_code)]

use std::process::ExitCode;

use anyhow::Context;
use tokio_util::sync::CancellationToken;

use octog::VERSION;
use octog::bootstrap::{
    Config, DataDirLease, LeaseError, ServiceLifecycleError, boot_id, build_persistent, cli,
};
use octog::contracts::errors::StorageError;

/// `ConfigError`: configuration loading or validation failed.
const EXIT_CONFIG_ERROR: u8 = 2;
/// `LeaseConflict`: the data-directory lease is held by another Runtime instance.
const EXIT_LEASE_CONFLICT: u8 = 3;
/// `PortOccupied`: binding the listen address failed.
const EXIT_PORT_OCCUPIED: u8 = 4;
/// Any other, unclassified error.
const EXIT_UNCLASSIFIED: u8 = 1;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1).peekable();
    if args.peek().is_some() {
        return cli::run(args);
    }

    let config = match Config::from_env() {
        Ok(config) => config,
        Err(error) => {
            return fail(
                EXIT_CONFIG_ERROR,
                anyhow::anyhow!(error).context("failed to load runtime configuration"),
            );
        }
    };
    let boot_id = match boot_id() {
        Ok(boot_id) => boot_id,
        Err(error) => {
            return fail(
                EXIT_UNCLASSIFIED,
                anyhow::anyhow!("the boot identity could not be established: {error}"),
            );
        }
    };
    // The lease is claimed before any storage is opened, so a second instance never reaches the
    // database; it is released when `lease` drops, which covers every path below.
    let lease = match DataDirLease::acquire(config.data_dir(), boot_id) {
        Ok(lease) => lease,
        Err(LeaseError::Conflict { pid }) => {
            let pid = pid.map_or_else(|| "pid unknown".to_string(), |pid| format!("pid {pid}"));
            eprintln!("Error: the data directory is leased by another octog instance ({pid})");
            return ExitCode::from(EXIT_LEASE_CONFLICT);
        }
        Err(error) => {
            return fail(
                EXIT_UNCLASSIFIED,
                anyhow::anyhow!(error).context("failed to claim the data directory"),
            );
        }
    };

    let exit_code = serve(config, boot_id);
    drop(lease);
    exit_code
}

/// Starts the runtime and serves until shutdown; maps the terminal error to its exit code.
fn serve(config: Config, boot_id: &str) -> ExitCode {
    let shutdown = CancellationToken::new();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to start async runtime")
    {
        Ok(runtime) => runtime,
        Err(error) => return fail(EXIT_UNCLASSIFIED, error),
    };
    let mut composition = match runtime
        .block_on(build_persistent(&config))
        .context("startup reconciliation failed")
    {
        Ok((composition, _outbox_publisher)) => composition,
        Err(error) => {
            // Composition preflight reports rejected configuration as a typed error; storage and
            // reconciliation failures stay unclassified.
            let code = composition_exit_code(&error);
            return fail(code, error);
        }
    };

    let mut service = composition
        .service()
        .expect("persistent composition wires the service lifecycle");
    service = service
        .with_shutdown_timeout(config.service().shutdown_timeout())
        .expect("configuration validates a positive shutdown timeout");

    let signal_shutdown = shutdown.clone();
    runtime.spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal_shutdown.cancel();
        }
    });

    tracing::info!(
        version = VERSION,
        boot_id,
        data_dir = %config.data_dir().display(),
        database = %config.database_path().display(),
        engines = ?composition.engine_ids(),
        chat = %composition.routing().chat(),
        task = %composition.routing().task(),
        bind = %config.service().bind(),
        "octog starting (Phase 7 service lifecycle)"
    );

    tracing::debug!(
        user_status = %format!(
            "octog {VERSION} — Phase 7 service; data_dir={}, engines={}, chat={}, task={}",
            config.data_dir().display(),
            composition.engine_ids().len(),
            composition.routing().chat(),
            composition.routing().task(),
        ),
        "startup status is available through the protocol and health boundary"
    );

    let result = runtime
        .block_on(service.serve(config.service().bind(), shutdown))
        .map_err(anyhow::Error::from);
    // Runtime drop can wait indefinitely for blocking filesystem calls; keep process exit bounded.
    runtime.shutdown_timeout(config.service().shutdown_timeout());
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let code = match error.downcast_ref::<ServiceLifecycleError>() {
                Some(ServiceLifecycleError::AddressInUse) => EXIT_PORT_OCCUPIED,
                _ => EXIT_UNCLASSIFIED,
            };
            fail(code, error)
        }
    }
}

/// Exit code of a failed composition: a typed configuration rejection is `2`, anything else `1`.
fn composition_exit_code(error: &anyhow::Error) -> u8 {
    if matches!(
        error.downcast_ref::<StorageError>(),
        Some(StorageError::InvalidConfiguration { .. })
    ) {
        EXIT_CONFIG_ERROR
    } else {
        EXIT_UNCLASSIFIED
    }
}

/// Reports the error the way `anyhow` prints a `Result` return and exits with `code`. The binary
/// installs no `tracing` subscriber, so stderr is the operator-facing channel.
fn fail(code: u8, error: anyhow::Error) -> ExitCode {
    eprintln!("Error: {error:#}");
    ExitCode::from(code)
}

#[cfg(test)]
mod tests {
    use super::{EXIT_CONFIG_ERROR, EXIT_UNCLASSIFIED, StorageError, composition_exit_code};

    #[test]
    fn composition_errors_are_classified_by_type() {
        let rejected = anyhow::Error::from(StorageError::InvalidConfiguration {
            reason: "evolution requires a Git source checkout".to_string(),
        })
        .context("startup reconciliation failed");
        assert_eq!(composition_exit_code(&rejected), EXIT_CONFIG_ERROR);

        let storage = anyhow::Error::from(StorageError::Unavailable {
            reason: "disk".to_string(),
        })
        .context("startup reconciliation failed");
        assert_eq!(composition_exit_code(&storage), EXIT_UNCLASSIFIED);
    }
}
