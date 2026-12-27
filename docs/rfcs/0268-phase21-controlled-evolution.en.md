---
title: "RFC 0268: Phase 21 — Controlled Evolution Skill / Tool / Core"
description: "Phase 21 proposal: capability-evolution contracts that cannot grant themselves authority — atomic Skill writes in the data directory, offline restricted tool validation, Worktree-isolated core changes with human approval."
---

[简体中文](0268-phase21-controlled-evolution.md) | English

- Proposal Name: `phase21_controlled_evolution`
- Start Date: 2026-12-19
- RFC PR: [octog/octog#268](https://github.com/octog/octog/pull/268)
- Tracking Issue: [octog/octog#221](https://github.com/octog/octog/issues/221)

# Summary

Phase 21 classifies every capability change into three risk tiers and fixes one path per tier
that **cannot grant itself authority**:

- **Skill Tier**: writes only Skill files inside the data directory; strict slug and path
  validation, symlink rejection, temp file + atomic rename, a dedicated Git audit repository
  inside the data directory records every change, rollback is a revert.
- **Tool Tier**: tool files pass a file-type and entry-point allow-list, then are validated in the
  existing Sandbox with **network off by default** and bounded resources and time; the content
  digest before and after validation must match; registration and revocation are explicit.
- **Core Tier**: core changes happen only inside a Runtime-created Worktree; a fixed stable
  commit, a path policy, the fmt/clippy/test/archcheck gates and human approval;
  **the Runtime has no authority to merge the default branch**.

The tier of a request is fixed at creation. A tier change is an explicit audit event and needs
**new** human authorization; failures and uncertain outcomes never silently escalate a tier.
Every request, validation result, human decision and final state goes into an append-only
audit ledger.

This RFC introduces no new dependency and does not change the dependency set allowed by the root
`Cargo.toml` (it only raises `phase` to 21 so that archcheck's implemented phase range covers
Phase 21); it does not implement Phase 22.

# Motivation

Spec §16 Phase 21 requires "prefer auditable Skill/Tool changes inside the data directory; only
enter Core Worktree and human approval when the Runtime core must change". Without a contract,
three risks stay open:

1. A model may read "write a Skill" as "edit product source" and bypass approval.
2. A tool file can be swapped after validation (TOCTOU), so the registered content is not the
   validated content.
3. A failing retry may "escalate" to a higher tier to try its luck.

This RFC fixes every row of spec §17.21 as a testable boundary, so implementation PRs only have
to follow this document.

# Guide-level explanation

1. The caller submits an `EvolutionRequest` with a `tier` (Skill/Tool/Core) and a target description.
   The Runtime validates that the target matches the tier (a Skill target must be inside
   `skills_dir`; a Tool target must be a directory to validate; a Core target must be a patch and
   a path list). A mismatch is `Rejected` without writing anything.
2. Each tier has one fixed pipeline: **validate → execute/validate → record audit → final
   state**. A failure stops at that step's failure state, never proceeds and never changes the
   tier.
3. Core enters `AwaitingApproval` after all gates pass, releases resource locks and waits for a
   human decision. On approval it re-acquires locks, validates the Worktree snapshot and
   atomically consumes a one-shot ticket, then marks `Applied`. `Applied` means "approved and
   gated", **not** "merged".
4. Only a human can change the tier: the request carries a new authorization reference, the
   Runtime records a `TierEscalated` / `TierDeescalated` audit event and moves the request back
   to `AwaitingApproval` at the new tier.

# Reference-level explanation

## 1. Tiers and states

```rust
pub enum EvolutionTier { Skill, Tool, Core }

pub enum EvolutionStatus {
    Requested,
    Validating,
    AwaitingApproval,
    Applied,
    Rejected,
    RolledBack,
    NeedsHumanCheck,
    Failed,
}

pub struct EvolutionRequest {
    pub request_id: RequestId,
    pub tier: EvolutionTier,
    pub target: EvolutionTarget,     // tier-specific payload, validated against tier
    pub stable_commit: Option<String>, // Core only, 40-hex, captured at creation
    pub authorization_ref: String,    // non-empty; the authority that allowed this tier
    pub created_at_millis: i64,
}
```

- A `target` that does not match `tier` (for example a Skill request carrying a patch) is
  `Rejected` at creation.
- An empty `authorization_ref` rejects creation; nothing is audited.
- `stable_commit` is allowed and required for Core only; a Skill/Tool request carrying
  `stable_commit` is `Rejected`.

## 2. Skill: atomic Skill writes inside the data directory

- **slug**: `^[a-z0-9][a-z0-9-]{0,62}$`. No path separators, no `..`, not empty.
- **relative path**: every segment of the target path `skills_dir/<slug>/...` must not be `..`,
  must not be absolute and must not contain NUL; after normalization it must still be inside
  `skills_dir` (compared segment by segment, not by string prefix).
- **symlink rejection**: run `symlink_metadata` on every existing component of the target path;
  if any component is a symbolic link (Unix) or carries the reparse-point attribute (Windows,
  read from `file_attributes()` of `std::fs::metadata`, no `unsafe`) → `Rejected` without
  touching the target.
- **atomic write**: create a temp file with the same prefix in the target's directory
  (`.<name>.tmp-<request_id>`), write the content, `sync_all`, `rename` to the target. On any
  failure: remove the temp file, leave the target unchanged, audit `Failed`.
- **digest**: compute the content digest (SHA-256, the same crate as the spec §10 Canonical JSON
  digest) before writing and re-read the target after writing; a mismatch → `NeedsHumanCheck`.
- **Git audit**: `audit_repo_dir` is a dedicated Git repository inside the data directory,
  `git init`-ed on first use. Every successful Skill write commits `skill: <slug>` with the
  request_id and digest in the body. The audit repository contains **only** audit commits,
  never product source; the product repository's `src/` is never a write target.
- **rollback**: `git revert --no-edit <commit>`, applied only to the audit repository; the Skill
  content is then restored from the previous commit in the audit repository. The rollback itself
  is a second audit event `RolledBack`.

## 3. Tool: offline restricted tool validation

- **file-type allow-list**: only `.py`, `.sh`, `.ps1`, `.js`. Any other extension (including no
  extension, `.exe`, `.dll`, `.so`, `.rs`, symbolic links) → `Rejected`, no process is spawned.
- **entry-point allow-list**: the request declares one entry relative path; that file must exist
  inside the directory to validate and must be in the type allow-list; a missing or
  out-of-bounds entry → `Rejected`.
- **validation**: executed through the existing `Sandbox` Port;
  `SandboxConfig.allow_network = false`, `cpu_count` / `memory_bytes` / `process_limit` come
  from `[evolution.tool]`, wrapped in `tokio::time::timeout(timeout_millis)`. A timeout →
  `Failed` and the container is cleaned up (the case where `create` has not returned a
  container ID is defined in §7).
  - Container parameters: the image is the `SandboxConfig` default `octog-sandbox-image` (no
    config key); the directory under validation is mounted read-write at `/workspace`, with a
    read-only root filesystem, `no-new-privileges` and `--network none`; the entry point runs
    under a fixed interpreter chosen by extension (`.py` → `/usr/bin/python3`, `.sh` → `/bin/sh`,
    `.ps1` → `/usr/bin/pwsh`, `.js` → `/usr/bin/node`). The writable mount is an existing Port
    capability; the post-validation digest consistency check is its compensating control.
    The image is operator-supplied, must contain the four interpreters above and must support
    the existing Adapter's startup command `/bin/sh -c "sleep infinity"`; a missing interpreter
    surfaces as a non-zero exit code and the request is `Failed`.
  - Mount boundary: the directory under validation must be located inside `data_dir`; the
    Runtime normalizes and checks the request-supplied path before `create`, and a path
    outside `data_dir` → `Rejected` with no container created. The threat model is accidental
    damage and out-of-bounds writes by non-malicious scripts, not adversarial code; the
    writable mount is covered by the before/after digest check, and a mismatch means the tool
    is never registered.
  - Audit: `ValidationStarted.gate = "tool_sandbox"`; on success `ValidationFinished.detail` records
    the digest that passed, and registration recomputes the current directory digest and compares it.
- **unavailable**: `SandboxError::Unavailable` → `Failed`; there is **no** host fallback.
- **digest consistency**: compute a canonical digest of the directory before validation
  (sorted relative paths + per-file content digest) and again after; a mismatch → `ValidationFinished` records `detail = "tampered"`, the
  request enters `NeedsHumanCheck`, no registration.
- **registration and revocation**: the registry entry is written to `tools/registry.json`
  inside the data directory (canonical JSON), **only** after a successful validation with a
  matching digest. Revocation deletes the entry. A failed registration (for example a disk
  error) leaves no entry.
  Revocation removes the registry entry and records `Applied → RolledBack`
  (`RolledBack{commit}`; `commit` carries the revoked entry's digest).

## 4. Core: Worktree-isolated core changes

- **Worktree**: created by the existing `GitWorktreeAdapter`, branch `evolution/<request_id>`,
  based on `stable_commit`. The Worktree directory is `worktree_root/<request_id>` (under the data directory), never
  inside the user's source checkout.
  If `worktree_root/<request_id>` already exists the request is `Rejected` and nothing is created. Creating the Worktree necessarily writes two kinds of metadata into the source repository's
  `.git`: `refs/heads/evolution/<request_id>` and `.git/worktrees/<allocated>` — that directory name is allocated by Git and may carry a suffix on a basename collision (for example `request11`), so the Runtime must not assume it equals `<request_id>`; after creation it reads the actual path with `git worktree list --porcelain` and records it on the request, and every later check and cleanup uses that recorded path; the Runtime may
  write **only** those two (plus Git's own reflog for the new ref under `.git/logs/refs/heads/evolution/`) and never touches the source repository's index, working files or `HEAD`.
- **stable commit**: captured at request creation, 40 hex characters. Until the patch is committed (Worktree creation, patch application, gates) the Worktree
  `HEAD` must equal `stable_commit`, otherwise `NeedsHumanCheck`; after the patch is committed, the approval binds to the `evolution/<request_id>` commit and requires its first parent to still equal `stable_commit`.
- **patch application**: the patch is applied only inside that Worktree. A hunk Git refuses → `Rejected` (audit `ValidationFinished` { gate: "core_patch", passed: false, detail: "patch does not apply" }), the same outcome as any other refused input; any other Git failure is a write failure whose partial content is discarded → `Failed`; when that restore fails → `NeedsHumanCheck` (detail = `"worktree cleanup unresolved"`) with the Worktree kept.
- **path policy**: every path touched by the patch must match one of
  `[evolution.core] allowed_paths`; any mismatch → `Rejected` and **gates do not run**. The
  Phase 22 Supervisor paths (the Supervisor crate path — to be fixed by the Phase 22 RFC,
  currently reserved as `crates/octog-supervisor/**`, `tools/archcheck/tests/fixtures/v5[5-9]_*`,
  `tools/archcheck/tests/fixtures/v6*_*`) are
  always forbidden at the policy layer, even if configured.
- **gates**: run inside the Worktree in order `cargo fmt --all -- --check`,
  `cargo clippy --locked --workspace --all-targets -- -D warnings`,
  `cargo test --locked --workspace`, `cargo run --locked --quiet -p octog-archcheck`, each
  with `gate_timeout_millis`. Any failure → `Rejected`; the audit records the failing gate, and a gate that cannot start is `Rejected` the same way.
  The gates run the patch's own code with a writable Worktree, so the Worktree's content digest is taken before the gates and again after **every** gate (tracked plus untracked non-ignored files that exist on disk, sorted relative path + Git mode + per-file SHA-256, the same canonical scheme as Tool; a symbolic link is digested by its target text and never followed; a path that is not valid UTF-8 is refused as malformed by the path policy and by the digest). A digest that differs after a gate → `Rejected` naming that gate (`"worktree changed during gate <gate>"`), the patch is discarded and nothing is committed. The path policy is evaluated once more after the last gate as a second control. When a stopped gate's whole process tree cannot be confirmed terminated → `NeedsHumanCheck` (detail = `"gate cleanup unresolved"`): the Worktree is kept and nothing is discarded.
  Gate-input integrity: the four gates run sequentially, one after another, on the same writable Worktree. The per-gate comparison detects a change a gate leaves behind for the next gate or for the commit, so the committed tree is the tree the last gate saw and the same tree every gate saw at its start. It does **not** prove that a gate did not change a file and restore it inside its own run; inputs are not immutable across gates (that needs a separate writable build location, future work). Gates are not sandboxed from the Worktree or from each other. After a gate's child exits on Unix the process group must be empty (otherwise its tree is killed and a bounded wait follows; failure → `CleanupUnresolved`); on Windows there is no group primitive without Job Objects (unsafe is banned), so a grandchild that outlives `cargo` on a normal exit is not detected there — see Unresolved questions.
- **commit the patch**: after every gate passes, commit the patch as a single commit on `evolution/<request_id>` (author = the Runtime identity) so the Worktree stays clean and a later `git worktree remove` cannot fail on uncommitted changes; the approval targets exactly that commit. A commit failure (for example a git identity or hook rejection) → `Failed`, audited as `ValidationFinished` { passed: false, detail: "commit_failed" }.
- **human approval**: after the patch is committed, go through the existing
  `ApprovalRepository::enter_waiting` (resource locks released); on approval re-acquire locks,
  validate the snapshot with `WorktreeStateValidator` and atomically consume a one-shot ticket
  (30-second TTL). Human rejection → `Rejected`; snapshot drift → `NeedsHumanCheck`; in both cases
  the Worktree is preserved for inspection. `HumanDecided` is written to the ledger **before** the approval gate makes the Task eligible to resume (binding, HEAD and first parent are verified first); it carries the approved commit, the snapshot hash approved at that time, the approver and the Task and Attempt the decision was given for, so recovery never depends on the approval row: startup prunes approvals whose Task no longer waits, and after a restart `decide` follows the decision on record, refuses a binding that is not the recorded Task and Attempt with `BindingMismatch` and writes nothing, re-validates the Worktree and records `Applied`; when the approval row is gone the Worktree is validated against the snapshot hash on the decision row (rows older than that field fall back to "the Worktree must be clean") and the ticket step is skipped — nothing executes after approval, so there is nothing left for a ticket to authorize. A crash between the decision row and the gate is completed by the retry with exactly one `HumanDecided`. Every status write is conditional on the stored status, the stored tier **and** the stored target (canonical payload): a restart that changed the tier in between, or a round trip such as Skill -> Tool -> Skill that replaced the target, is a `Conflict` and nothing is written. After the commit, `run` requires a clean Worktree before it captures the snapshot to approve; an uncommitted edit must never become part of what is approved.
- **no automatic merge**: the Runtime has no path that merges into the default branch. After
  `Applied` a human decides whether to open a PR / merge.

## 5. Audit

The audit ledger is append-only (the adapter has no UPDATE/DELETE path). Event types:

| Event | Trigger | Required fields |
|---|---|---|
| `RequestCreated` | request passes validation | request_id, tier, authorization_ref |
| `TierEscalated` / `TierDeescalated` | human-initiated tier change | old/new tier, the **new** authorization_ref |
| `ValidationStarted` / `ValidationFinished` | Skill write, Tool validation, Core gates and the patch commit | result (including the failed gate name); Tool additionally records `gate = "tool_sandbox"` and, on pass, the directory digest |
| `ValidationStarted { gate = "core_escalation" }` | the request is restarted after a tier change (`AwaitingApproval → Requested`) | this row is the restart marker of a tier change: only a `Requested` / `AwaitingApproval` request may change tier; a `Validating` or terminal request is refused before anything is written |
| `AwaitingApproval` / `HumanDecided` | Core approval | decision, approver, approved commit, snapshot hash approved at that time, Task and Attempt |
| `Applied` | successful final state | digest / commit |
| `RolledBack` | rollback complete | commit rolled back to; for Tool revocation, the revoked entry's digest |
| `Failed` / `NeedsHumanCheck` | failure or uncertainty | sanitized reason |

Audit content contains no prompt, model output, credential or full path; paths are recorded
only as data-directory-relative paths.

## 6. Configuration

```toml
[evolution]
skills_dir = "skills"          # relative to data_dir; must resolve inside data_dir
audit_repo_dir = "evolution-audit"
tools_registry = "tools/registry.json"
worktree_root = "worktrees"          # root of Core Worktrees; must resolve inside `data_dir` with no `.git` found walking up

[evolution.tool]
cpu_count = 1.0
memory_bytes = 268435456
process_limit = 128
timeout_millis = 120000

[evolution.core]
stable_commit = "<40-hex>"      # format checked at startup; existence is bound by the request
allowed_paths = ["src/runtime/"]
gate_timeout_millis = 1800000
worktree_retention_millis = 604800000   # how long a final-state Worktree is kept (default 7 days)
```

- `worktree_root` must satisfy two conditions at once: it is inside `data_dir`, and walking up from it must find no `.git` at all (so it is not inside any Git work tree). When `data_dir` itself lives inside a source checkout (for example a local development setup pointing `data_dir` at `workspace/` inside the repository), the two conditions cannot both hold and startup fails with `InvalidConfig` before the service loop is entered; this is a deliberate fail-fast — the §4 Worktree isolation promise outranks local convenience, so `data_dir` must live outside the repository.
- Unknown keys, missing keys, paths that resolve outside `data_dir`, or an invalid
  `stable_commit` → `InvalidConfig` at startup; the service loop is not entered.
- `allowed_paths` must not be empty; containing Supervisor paths → `InvalidConfig`.

## 7. Artifact ownership and cleanup

| Artifact | Owner | Cleanup |
|---|---|---|
| Skill temp file | Skill pipeline | removed on failure; does not exist after success |
| Skill target file | data directory | restored by rollback; never deleted automatically |
| audit repository commits | data directory | never deleted; rollback appends a revert commit |
| Tool directory under validation | caller (inside data directory) | cleaned by the caller after the final state |
| Tool Sandbox container | Sandbox Port | `stop` then `cleanup` on timeout/failure/completion; when the Runtime crashes during validation or `create` times out without returning a container ID, the leftover container is not reconciled automatically and the request stays in `Validating` for a human to handle (see "Manual identification and recovery of leftover containers") |
| Tool registry entry | data directory | deleted on revocation |
| Core Worktree | Runtime | kept after the final state until `worktree_retention_millis` expires, then removed by `GitWorktreeAdapter`; the patch is committed on the branch so the Worktree is clean; **never** deletes uncommitted content — if the Worktree still has uncommitted changes, cleanup is skipped and `NeedsHumanCheck` is recorded; ignored files other than the gate build output (`target/`) keep the Worktree as well, because a non-forced `git worktree remove` would delete them; a request that ended in `NeedsHumanCheck` keeps its Worktree and branch whatever the window — an operator removes them after inspection. The patch is applied only onto a clean Worktree (`Rejected` otherwise, nothing touched). |
| Core branch ref `refs/heads/evolution/<request_id>` and the Git-allocated `.git/worktrees/<allocated>` | Runtime | removed together with the Worktree (after `worktree_retention_millis`): `git worktree remove` (removes `.git/worktrees/<allocated>`) then `git branch -D evolution/<request_id>` (removes the ref and its reflog); no other ref is touched |
| audit rows | data directory | never deleted |

## 8. Observability

- Counters `evolution_requests_total{tier,status}` and `evolution_gate_failures_total{gate}`.
- Logs contain only request_id, tier, status and a sanitized reason.

## 9. Test mapping (spec §17.21)

| §17.21 row | Test |
|---|---|
| Skill path traversal | `skill_rejects_parent_traversal_and_absolute_paths` |
| Skill symlink | `skill_rejects_symlinked_component_without_touching_target` |
| Skill atomic replace failure | `skill_rename_failure_removes_temp_and_leaves_target_untouched` |
| Skill Git audit and rollback | `skill_apply_commits_audit_and_rollback_reverts_content` |
| Skill never writes product `src/` | `skill_never_writes_outside_skills_dir` |
| Tool network off by default | `tool_passes_allow_network_false_to_sandbox` |
| Tool timeout | `tool_timeout_fails_and_cleans_up_without_registering` |
| Tool resource limits | `tool_passes_configured_limits_to_sandbox` |
| Tool disallowed file type / entry | `tool_rejects_disallowed_file_type_or_missing_entry_before_spawn` |
| Tool tampering after validation | `tool_tampered_after_validation_needs_human_check_and_does_not_register` |
| Tool failed registration rollback | `tool_failed_registration_leaves_no_registry_entry` |
| Core stable commit | `core_stable_commit_mismatch_needs_human_check` (also asserts that after the commit a first parent other than `stable_commit` → `NeedsHumanCheck`) |
| Core Worktree isolation | `core_patch_applies_only_inside_runtime_worktree` |
| Core forbidden path | `core_rejects_forbidden_path_before_running_gates` |
| Core gate failure | `core_gate_failure_rejected_without_requesting_approval` |
| Core human rejection | `core_human_rejection_preserves_worktree_and_never_merges` |
| Core unapproved merge | `core_has_no_runtime_path_to_merge_default_branch` |
| Skill/Tool never escalate | `skill_tool_failure_never_escalates_tier` |
| tier change audit and re-authorization | `tier_change_requires_new_authorization_and_is_audited` |
| Tool mount boundary | `tool_rejects_directory_outside_data_dir_before_sandbox_create` |
| digest recomputed at registration | `tool_register_rejects_directory_changed_after_validation` |
| Docker Sandbox Adapter assembled only when `[evolution]` is configured, unreachable elsewhere | `composition_assembles_tool_only_when_evolution_is_configured`, `composition_does_not_expose_sandbox_outside_tool` |
| user source checkout untouched | `evolution_never_writes_user_source_checkout` (asserts: apart from `refs/heads/evolution/*`, their reflog and `.git/worktrees/*`, the source repository's index, working tree and `HEAD` are unchanged); `evolution_config_rejects_worktree_root_inside_any_git_worktree` (the §6 fail-fast rule) |
| immutable Phase 22 boundary | `core_rejects_supervisor_paths_even_if_configured`; archcheck fixtures `v55_phase21_allowlist` / `v56_phase21_denied` pin the gate phase |

# Drawbacks

- Core still needs a human to merge; this is deliberate, since automatic merging would erase the
  meaning of "human approval".
- The audit repository and the registry are new persistent artifacts in the data directory and
  must be covered by the backup policy.
- `worktree_root` must not sit inside any Git work tree, so a local development deployment that keeps `data_dir` inside the source checkout (such as `workspace/`) will not start; this is the deliberate fail-fast described in §6.
- On Windows the reparse-point check relies on `file_attributes()` without `unsafe` and cannot
  distinguish every reparse kind; this RFC chooses "reject all" over precise classification.

# Rationale and alternatives

- **Fixed tier vs runtime-adaptive tier**: adaptive lets the model "try another tier" after a
  failure, which is exactly what this RFC forbids; a fixed tier with explicit audited changes is
  simpler and more auditable.
- **Tool host fallback vs failure**: a host fallback would turn validation into "run arbitrary
  scripts on the user's machine"; failure is safer.
- **Core automatic merge vs human merge**: automatic merge requires the Runtime to hold write
  authority over the default branch, which conflicts with the spec §9 permission enforcement point;
  human merge keeps the final enforcement point.

# Prior art

- Spec §10 Worktree snapshots and approval tickets; the human-verification model of the §12
  Operations Ledger; the Phase 6 `Sandbox` Port (Docker CLI, no host fallback).

# Unresolved questions

- The backup/export format of the audit repository is left to a deployment RFC; this document
  only fixes "inside the data directory, append-only".
- The Core source checkout is currently the workspace the binary was built from (startup fails when `[evolution]` is configured and that directory is not a primary checkout: the preflight requires `.git` to be a directory and confirms through an environment-isolated `git rev-parse` that the directory is the repository root and its Git directory is exactly `<root>/.git`; the error carries no absolute path); a configurable source-checkout key needs an amendment to this RFC.
- The four Core cargo gates run with the service account's own permissions (the Worktree is writable and its dependency cache is reachable), not under a restricted identity; `[evolution.core] allowed_paths` constrains what is committed, not the gate processes themselves. Phase 21 accepts this limitation; a restricted execution identity needs an amendment to this RFC.
- On Windows a grandchild that outlives `cargo` on a normal gate exit is not detected (no process-group primitive without Job Objects, which are `unsafe` here); `taskkill /T /F` still runs on timeout and cancellation. Unix closes the gap with the post-exit process-group check. The Core source checkout must be a primary checkout (`.git` directory); linked worktrees are refused at startup, before the ledger is opened or reconciled.

# Future possibilities

- Skill discovery and hot-reload for Skill (needs alignment with the Phase 13 memory directory
  layout, separate RFC).
- Multi-entry signature verification for Tool.
- Read-only mount and naming / startup reconciliation of leftover containers for Tool (needs a `Sandbox` Port extension).

# Manual identification and recovery of leftover containers

The existing Adapter neither names nor labels containers, and when `create` times out the Runtime never receives a container ID, so a leftover container can only be handled by the operator:

1. Confirm that no Tool validation is running (no Tool request in `Validating` with an active validation in the ledger, no validation in progress in the service log).
2. `docker ps -a --filter ancestor=octog-sandbox-image` lists every container of that image. In production the image is used only by Tool, so once step 1 holds every listed container is a leftover.
3. Read the mount source with `docker inspect <id> --format '{{json .Mounts}}'` and compare it with the target directory of the Tool requests left in `Validating`, only to narrow down the "potentially affected" requests; when several requests share a directory, the owning request of a container cannot be asserted, so do not guess by the closest time.
4. Treat every container listed under step 1 as a leftover: remove it with `docker rm -f <id>`; then record all potentially affected requests as `NeedsHumanCheck` (detail = `"interrupted"`) so a human inspects the directory and decides between requesting again and `Rejected`.

# Manual reconciliation of a registry/ledger disagreement

The registry entry and the audit ledger can disagree after an interrupted registration or
revocation (the Runtime returns `RecoveryRequired` when its compensation fails; a process that
stops between the rename and the ledger commit returns nothing at all). The Runtime never
replays automatically and never executes an orphaned entry; a human reconciles as follows, and
every step is audited:

1. Entry present while the request is not `Applied`: delete the entry from `tools/registry.json`
   and record the request as `Rejected`.
2. Request `Applied` while the entry is absent: record the request as `NeedsHumanCheck`; a human
   then either registers it again (after a fresh validation) or revokes it.

# Amendments

- v1 (2026-12-19): initial proposal.
- v2 (2026-12-19): the amendment required by spec §14.1 / §17.6: Tool validation is the only sanctioned production assembly of the Docker Sandbox Adapter, and only when `[evolution]` is configured; adds the container parameters, the mount boundary and threat model, the fixed interpreters, the audit `gate` and digest binding, and the human-handling semantics for leftover containers and requests left in `Validating`.
- v3 (2026-12-19): Tool revocation is an audited transition: it removes the registry entry and records `Applied → RolledBack`, with `RolledBack{commit}` carrying the revoked entry's digest.
- v4 (2026-12-19): adds the appendix on manual reconciliation of a registry/ledger disagreement: entry without `Applied` → delete the entry and record `Rejected`; `Applied` without the entry → record `NeedsHumanCheck`, then re-register or revoke; no automatic replay.
- v5 (2026-12-19): lists a configurable Core source-checkout key under unresolved questions: the checkout is the build-time workspace today, startup fails when it is missing, and a configurable key needs an amendment to this RFC.
- v6 (2026-12-19): lists `Core gates run with the service account's permissions, not a restricted identity` under unresolved questions; Phase 21 accepts the limitation.
- v7 (2026-12-19): per-gate digest (path + mode + SHA-256), corrected gate-input integrity statement; `HumanDecided` carries the Task/Attempt and precedes the gate; tier-conditional status writes; `NeedsHumanCheck` and ignored-file Worktrees are never removed by retention; primary-checkout-only Core source; Windows post-exit descendant limitation listed.
- v8 (2026-12-19): `HumanDecided` records the approved snapshot hash and uses it on both resume paths; `run` requires a clean Worktree after the commit before capturing the snapshot; status writes are conditional on the target as well; the binding check precedes both recovery branches (`BindingMismatch`, no write); an approval is never adopted once a decision is durable; the Task-first halt is retryable; a confirmed missing Worktree halts like HEAD drift; the preflight confirms the primary checkout through Git.
- v9 (2026-12-19): the snapshot carries `clean`; the hash and the cleanliness verdict come from one `status` observation (untracked included) and `run` uses that verdict instead of a separate post-commit pre-check; an unreadable or still-dirty Worktree after the commit records `Failed{reason}`; the Running-path `halt_task` is Task-first and retryable through the Task event marker (including the attempt); after startup reconciliation prunes the approval row, the recorded halt is completed through that marker (Task/Attempt binding still verified, unrelated halts still refused); the lock release re-reads the Task status immediately before releasing and releases only while it is still `NeedsHumanCheck`; preflight strips only the record terminator of `--show-toplevel` / `--absolute-git-dir`; `normalize_repo_path` drops empty and `.` segments; the start point must be a commit object; `resolve` reports a prunable or absent checkout directory as `Missing`; `discard_changes` verifies the result and returns `CleanupUnresolved` when changes remain; only the `target/` directory counts as gate output.
- v10 (2026-12-20): composition resolves the data directory to an absolute path before joining the Worktree root and hands only that absolute root to both adapters (`git -C` reads a relative path under the source checkout); preflight strips only the trailing LF on Unix and CRLF on Windows; the configuration loader uses the same component-aware Supervisor-prefix matcher as the runtime (`..` is still refused outright); `remove_branch` runs `git worktree prune` before deleting the branch only when the checkout directory is confirmed absent, and returns `CleanupUnresolved` without deleting anything when the directory is still there (including one that lost its `.git` file); the lock release is `release_all_if_status`, with the status fence and the delete in one `BEGIN IMMEDIATE` transaction so a requeued Task keeps its new leases; once the Task is `Completed` a later `decide` retries the release (fenced on `Completed`) instead of waiting for the lease TTL; the Port default for `release_all_if_status` fails closed with `Unfenced` when a repository does not implement the fence instead of falling back to an unconditional release.
