# octog documentation

English | [简体中文](README.zh-CN.md)

This directory is the default location for octog project documentation. The repository root keeps
only project-level metadata (README, license, collaboration rules, etc.); the "read before changing
code" layer consists of the root `AGENTS.md` and `PROJECT_SPEC.md` in this directory.

## Layout

```text
docs/
├── README.md        # This index
├── README.zh-CN.md  # Chinese index
├── PROJECT_SPEC.md  # Project specification: single source of truth for requirements (Chinese)
├── API.md           # Current production HTTP API and wiring boundary
├── CONFIGURATION.md # Current configuration surfaces, defaults and failure boundaries
├── TROUBLESHOOTING.md # Triage paths for startup, Supervisor, data, and rollback
├── DATA_LAYOUT.md   # Data directory, SQLite table groups and Supervisor anchor
├── DEPLOYMENT.md    # Deployment, verification and rollback
├── EVALUATION.md    # Dev-only evaluation harness and evidence reports
├── RECOVERY_BOUNDARIES.md # Failure detection, recovery, supervision, and rescheduling boundaries
├── *.zh-CN.md       # Chinese copies of the operation guides above
└── rfcs/            # Substantial design proposals (Request for Comments)
    ├── README.md        # RFC process and rules (Chinese)
    ├── README.en.md     # Same as above, in English
    ├── 0000_example.md  # RFC template (Chinese)
    ├── 0000_example.en.md  # RFC template (English)
    ├── 0012-dual-engine.md     # Phase 1 dual-engine adapters (Chinese)
    └── 0012-dual-engine.en.md  # Same as above, in English
```

RFC numbers match the PR numbers that submitted them ([`0012`](https://github.com/octog/octog/pull/12)
is the Phase 1 dual-engine design proposal).

The repository root also contains `README.md` (English) and `README.zh-CN.md` (Chinese), kept in
sync, plus the repository collaboration rules `AGENTS.md` — deliberately kept at the root; this
index only links to it and explains responsibilities rather than duplicating its content.

## Reading order

**Operator path**

1. [Quick start](../README.md#quick-start) — build, start the service, and call the minimal API.
2. [Deployment and rollback](DEPLOYMENT.md) — startup, health checks, Supervisor, verification, and rollback.
3. [Configuration reference](CONFIGURATION.md) — main service environment variables, signal file, and Supervisor configuration.
4. [Troubleshooting](TROUBLESHOOTING.md) — exit codes, health checks, process trees, data, and rollback failures.
5. [Data directory layout](DATA_LAYOUT.md) — current persistence paths, table groups, audit and cleanup prohibitions.
6. [Current HTTP API](API.md) — routes reachable from the main service, request shapes, and fail-closed boundaries.
7. [Evaluation harness](EVALUATION.md) — regression datasets, deterministic graders, and immutable evidence reports.

**Developer path**

1. [Project specification](PROJECT_SPEC.md) — goals, architecture, state machine, locks, approvals, ledger, recovery semantics, and phase plan. **Read before changing code; it is also the single source of truth for requirements.**
2. [Failure detection, recovery, supervision, and rescheduling](RECOVERY_BOUNDARIES.md) — how Watchdog, startup reconciliation, the Supervisor, and the Orchestrator divide failure handling.
3. [Repository collaboration rules](../AGENTS.md) — dependency direction, phase gates, acceptance commands, submission and review requirements.
4. [Current HTTP API](API.md) — wired contracts; every new entry point must synchronize source and documented boundaries.
5. [RFC process](rfcs/README.en.md) — when an RFC is required, how to write one, and how it is reviewed.
6. [Evaluation harness](EVALUATION.md) — how to add a regression case, how graders decide, and how to read a report.

Acceptance evidence for each phase (exact SHA, PASS / FAIL / BLOCKED / NOT_RUN) is recorded in the
closing comment of the corresponding GitHub Issue; this directory no longer keeps phase report
files.

### Phase 0–17 historical acceptance snapshot index

| Phase | Evidence Issue |
| --- | --- |
| 0 | [#243](https://github.com/octog/octog/issues/243) |
| 1 | [#23](https://github.com/octog/octog/issues/23) |
| 2 | [#30](https://github.com/octog/octog/issues/30) |
| 3 | [#35](https://github.com/octog/octog/issues/35) |
| 4 | [#50](https://github.com/octog/octog/issues/50) |
| 5 | [#58](https://github.com/octog/octog/issues/58) |
| 6 | [#74](https://github.com/octog/octog/issues/74) |
| 7 | [#84](https://github.com/octog/octog/issues/84) |
| 8 | [#108](https://github.com/octog/octog/issues/108) |
| 9 | [#116](https://github.com/octog/octog/issues/116) |
| 10 | [#128](https://github.com/octog/octog/issues/128) |
| 11 | [#137](https://github.com/octog/octog/issues/137) |
| 12 | [#155](https://github.com/octog/octog/issues/155) |
| 13 | [#169](https://github.com/octog/octog/issues/169) |
| 14 | [#175](https://github.com/octog/octog/issues/175) |
| 15 | [#188](https://github.com/octog/octog/issues/188) |
| 16 | [#200](https://github.com/octog/octog/issues/200) |
| 17 | [#204](https://github.com/octog/octog/issues/204) |

These comments preserve verbatim snapshots of the reports before deletion; repository-relative
links inside them may no longer resolve, and later corrections and current status remain governed
by the corresponding Issue, PR, and exact-Head CI evidence.

## Documentation rules

- Authority order: the specification is the authoritative source for **requirements**; RFCs record
  **design intent**; source code is the authoritative source for **implemented behavior**. Resolve
  disagreements in that order.
- API documentation describes only behavior reachable through production wiring. Library-level
  capabilities, real external integration status, and evolution pipelines unreachable over HTTP
  must retain explicit boundaries and must not be presented as public entry points.
- Safety invariants in the specification (state machine, locks, approval tickets, side-effect
  ledger, recovery rules) must not be silently rewritten by documentation or RFCs; when a change is
  truly required, the specification revision ships in the same PR as its RFC. Do not edit the spec
  first or open a follow-up PR.
- This repository is public, and documentation must be readable by external readers: do not name
  customers or partners, do not link to documents that require intranet authentication, and cite
  only public issues / PRs / RFCs / upstream documentation.
- Code examples must match the specification; specification changes must synchronize related docs.
- Synchronize this index when submitting documentation changes.
- Language rules are in [AGENTS.md](../AGENTS.md) "Language rules": code comments, PR titles and
  bodies are English; README maintains English and Chinese versions in sync; operation guides are
  English-first with `.zh-CN.md` translations; the specification remains Chinese until its English
  translation lands.
