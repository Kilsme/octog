# octog data directory layout

English | [简体中文](DATA_LAYOUT.zh-CN.md)

This document describes the runtime data that the current main service and Supervisor actually read
and write under `OCTOG_DATA_DIR`. Not every target structure in the specification is wired yet; this
page records only currently observable paths and separates safe cleanup from prohibited cleanup. The
default data directory is `~/.octog/workspace` under the platform home.

## Top-level paths

| Path | Created by | Contents | Cleanup rule |
| --- | --- | --- | --- |
| `octog.db` | Main service | Primary SQLite database. WAL mode, `synchronous=FULL`, foreign keys enabled | **Do not delete.** Must be retained for rollback, rebuild, and troubleshooting |
| `octog.db-wal` / `octog.db-shm` | SQLite | WAL companion files | Do not delete separately. Only back up or migrate the database as a whole after shutdown |
| `octog.lock` | Main service | Data directory lease: `pid`, `boot_id`, `acquired_at_millis` | Delete only after confirming the recorded pid does not belong to octog |
| `supervisor/` | Supervisor | Contains the `stable.json` stability anchor | Handle manually only when deliberately giving up rollback capability; never hand-forge contents |
| `skills/` | Evolution Skill, configurable | Skill Tier files | Writable only through the Skill Port; do not treat as an ordinary directory to clean |
| `evolution-audit/` | Evolution Skill, configurable | Standalone Git audit repository | Append-only audit facts; do not delete |
| `tools/registry.json` | Evolution Tool, configurable | Registry of digests of validated tool directories | Do not hand-edit digests or bypass validation results |
| `worktrees/` | Evolution Core, configurable | Core Worktree root | Retention cleanup only handles safe terminal states; inspect manually suspended or abnormal content first |

Relative paths such as `skills/` can be adjusted through `evolution` configuration but must remain
inside `OCTOG_DATA_DIR`; this table uses the default conventional names. When `evolution` is not
configured, these paths are not created.

## SQLite table groups

The database is created incrementally by `migrations/0001_initial.sql` through
`0022_task_monitoring_indexes.sql`. Migration 0021 binds each resource lease to an Attempt
and discards legacy leases whose Attempt ownership cannot be verified. Recovered execution must
reacquire them. Migration 0022 adds two task indexes for monitoring and watchdog scans.
See the [upgrade procedure](DEPLOYMENT.md#upgrading-a-large-task-database).

| Table group | Tables | Purpose |
| --- | --- | --- |
| Task lifecycle | `sessions`, `tasks`, `task_events`, `attempts` | Task, event ledger, attempt, and session binding |
| Resources and approval | `resource_locks`, `approvals`, `sandbox_tickets` | Resource locks, approval state, Worktree snapshots, and one-time tickets |
| Side-effect ledger | `operations`, `idempotency_keys`, `operation_reviews` | External side-effect execution records, idempotency keys, and manual review |
| Outbox | `outbox` | At-least-once event delivery with consumer-side idempotency |
| Memory | `memory_fts`, `memory_fts_state` | Derived search index for Markdown Memory; Markdown remains the authoritative data |
| Trusted host | `retention_orchestration_attempts`, `retention_orchestration_outcomes` | Retention orchestration attempts, outcomes, and audit cursor |
| Signal | `external_signals`, `signal_source_state`, `signal_source_files` | 0-token signal deduplication, source state, and directory snapshots |
| Notice | `notice_topics`, `notice_intents`, `notice_operations`, `notice_decisions`, `notice_operation_reviews`, `notice_events` | Notification Policy, Inbox, notice delivery, review, and event ledger |
| Evolution | `evolution_requests`, `evolution_audit` | Skill/Tool/Core requests and append-only audit |
| Internal | `engine_configs`, `_sqlx_migrations`, `sqlite_sequence` | Engine identity metadata, migration versions, and SQLite internal state |

Task state, `task_events`, and `outbox` are committed in the same `BEGIN IMMEDIATE` transaction. Do
not UPDATE these tables directly through external scripts; that bypasses the state machine, locks,
approval tickets, and side-effect ledger.

## Evolution Worktree boundary

A Core Worktree lives at `<data_dir>/<worktree_root>/<request_id>`, with branch name
`evolution/<request_id>`. Git also writes `refs/heads/evolution/<request_id>` and the
Git-allocated `.git/worktrees/<allocated>` inside the source repository's `.git`. This is deliberate
isolation: the Runtime does not write the user's source repository index, working tree, or `HEAD`.

Automatic retention cleanup runs only in safe terminal states. The following content is never
deleted automatically:

- The Worktree has uncommitted content.
- Ignored files exist outside `target/`.
- The request ends in `NeedsHumanCheck`.

In these cases, inspect the content manually first, then run `git worktree remove` as needed and
delete the corresponding `evolution/*` branch.

## Supervisor anchor

`supervisor/stable.json` is written only by `octog-supervisor anchor` when the candidate is checked
out and the stable version is still running. Its content is canonical JSON: `commit`,
`first_parent`, `recorded_at_millis`. Before rollback, the Supervisor also requires that the current
`HEAD` equals `anchor.first_parent`, `HEAD^` equals `anchor.commit`, the working tree is clean, and
the managed-root relationship holds. If any condition fails, rollback is refused; do not treat the
anchor as an editable configuration switch.

## Backup and migration

- Stop the process before backing up so the primary SQLite database and WAL companion files are
  consistent.
- Preserve `_sqlx_migrations`. An older binary that encounters migrations from a higher version
  refuses to start with `VersionMissing`; changed migration content refuses to start with
  `VersionMismatch`. This is fail-closed; do not delete migration records to bypass it.
- Evolution audit and the side-effect ledger are durable facts; recovery must not replay
  `Executing` or fabricate `Unknown`.
- `worktrees/` may reference metadata in the source repository's `.git`. Do not delete half a
  Worktree; handle it together with Git's Worktree metadata.
