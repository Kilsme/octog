// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Pure decision core (RFC 0269 §2, §4–§9): probe budget, exit classification, rollback
//! eligibility E0–E6, the single-use counters and diagnostic sanitization. Delivered with #279
//! in `decision.rs`; this layer performs no IO. `config` parses the configuration document, which
//! is pure text work, so it lives here rather than in `contracts` (which names no external crate).

pub mod config;
pub mod decision;
