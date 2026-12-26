// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Sensitive-output boundary regression tests (octog/octog#63).
//!
//! The tests pin four output surfaces against synthetic credentials, tokens, URL credentials,
//! private paths and raw transcript material:
//!
//! 1. the ledger and structured log fields (the Phase 7 audit and metrics export, and the
//!    fields of `tracing` events);
//! 2. error chains (`Display`, `Debug`, the source chain and context wrappers);
//! 3. `tracing` span fields, including values that `#[instrument]` records automatically;
//! 4. the arguments and environment of child processes. The arguments of the MCP server, the
//!    ACP agent, the cargo gate and the worker are compared with what was configured. The shell receives
//!    one command line, so only its environment is asserted (`child_process` says which spawn
//!    site covers what).
//!
//! Every fixture value is synthetic. No test reads the developer's home directory, opens a
//! network connection or starts a real model or MCP service.
//!
//! Two kinds of assertion are kept apart on purpose:
//!
//! - a surface whose contract is to **reject** input is asserted with a fail-closed check: the
//!   secret is absent, and nothing was passed on;
//! - a surface whose contract is to **redact** is asserted with a redaction check: the marker is
//!   present and the surrounding text is kept, so a legitimately redacted line is not reported
//!   as a failure.
//!
//! If a test here exposes a product defect, the result is reported as `FAIL` or `BLOCKED`; the
//! product code is changed only when the maintainer authorizes the fix. That happened once:
//! `child_process::acp_agent_stderr_with_a_credential_reaches_no_output` reported the standard
//! error of an ACP agent in the startup error and in a `tracing` field (`FAIL`, octog/octog#74).
//! The maintainer authorized the product fix inside this pull request; the product now withholds
//! the text and reports its size, and the item is `PASS`.

// The test files of the four surfaces live in a directory of their own, so they are not
// mistaken for standalone integration tests.
#[path = "sensitive_output_boundary/child_process.rs"]
mod child_process;
#[path = "sensitive_output_boundary/error_chain.rs"]
mod error_chain;
#[path = "sensitive_output_boundary/ledger.rs"]
mod ledger;
#[path = "sensitive_output_boundary/support/mod.rs"]
mod support;
#[path = "sensitive_output_boundary/tracing_fields.rs"]
mod tracing_fields;
