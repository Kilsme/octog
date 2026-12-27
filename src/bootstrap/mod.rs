// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Bootstrap and composition layer.
//!
//! `composition_root.rs` is the single place allowed to wire concrete adapters (spec §3.2 item
//! 6). Phase 0 had configuration loading only; Phase 1 adds the composition root and the engine
//! routing configuration.

pub mod boot_identity;
pub mod cli;
pub mod composition_root;
pub mod config;
pub mod data_dir_lease;

pub use crate::runtime::service_lifecycle::ServiceLifecycleError;
pub use boot_identity::{
    BUILD_COMMIT, BUILD_COMMIT_UNKNOWN, BootIdentityError, ENV_BOOT_ID, boot_id,
};
pub use composition_root::{
    Composition, build, build_persistent, build_persistent_with_core_source,
};
pub use config::{
    Config, ConfigError, ENV_DATA_DIR, ENV_ENGINE_CHAT, ENV_ENGINE_FALLBACK_CHAT,
    ENV_ENGINE_FALLBACK_TASK, ENV_ENGINE_TASK, ENV_LLM_API_KEY_ENV, ENV_LLM_BASE_URL,
    ENV_LLM_MODEL, ENV_LLM_PROVIDER, ENV_LLM_TASK_API_KEY_ENV, ENV_LLM_TASK_BASE_URL,
    ENV_LLM_TASK_MODEL, ENV_LLM_TASK_PROVIDER, ENV_SERVICE_BIND, ENV_SERVICE_SHUTDOWN_TIMEOUT_MS,
    ENV_SIGNAL_SOURCES_FILE, EvolutionCoreSettings, EvolutionSettings, EvolutionToolSettings,
    LlmSettings, ServiceConfig, SignalSourceSettings, default_data_dir, default_data_dir_from,
    engine_config_from_values, evolution_from_yaml, llm_engine_from_values,
    service_config_from_values, signal_sources_from_yaml,
};
pub use data_dir_lease::{DataDirLease, LEASE_FILE_NAME, LeaseError};
