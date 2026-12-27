// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! octog-supervisor: the immutable process supervisor of Phase 22 (RFC 0269).
//!
//! The Supervisor starts the octog service process, proves with a bounded startup probe that the
//! process behind the port is the one started now at the expected commit, and performs at most one
//! controlled rollback when every safety condition is provable.
//!
//! It is a product crate isolated from the business Runtime: it depends on neither octog,
//! storage, engines, MCP nor model SDKs, and no product crate depends on it. `tools/archcheck`
//! enforces this by crate name (RFC 0269 §11, rules R1–R4).
//!
//! Layout (RFC 0269 §11): [`contracts`] holds the Port traits and the configuration error,
//! [`domain`] the pure decision core and the configuration parser, [`adapters`] the process,
//! probe, Git, anchor and clock adapters, and [`bootstrap`] the executor (`run`) and the
//! composition root.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod adapters;
pub mod bootstrap;
pub mod contracts;
pub mod domain;
