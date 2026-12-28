// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Core contracts.
//!
//! This is the **only** boundary between the core and infrastructure: Port signatures may
//! only mention domain types, primitive types and domain errors. Driver types and
//! transaction handles are forbidden (spec §4.6).

pub mod agent_spec;
pub mod errors;
pub mod events;
pub mod evolution;
pub mod evolution_core;
pub mod evolution_skill;
pub mod harness;
pub mod memory;
pub mod models;
pub mod monitoring;
pub mod notices;
pub mod operation_review;
pub mod orchestration;
pub mod permissions;
pub mod ports;
pub mod readiness;
pub mod reconciliation;
pub mod sandbox;
pub mod signals;
pub mod skills;
