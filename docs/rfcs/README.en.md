# octog RFCs

English | [简体中文](README.md)

An RFC (Request for Comments) records a substantial design proposal and the decisions made
around it. An RFC describes **design intent**, not shipped behaviour or implementation status;
shipped public capabilities are defined by the source code.

The RFC process gives substantial changes one consistent path, so maintainers and contributors
agree on the design before implementation starts. Small changes (bug fixes, documentation
improvements, small internal refactors) go through a normal PR and need no RFC.

## Language requirement

An RFC is a permanent design record for outside readers, so it must be submitted **in both
Chinese and English**:

- file names come in pairs: `NNNN-name.md` (Chinese) and `NNNN-name.en.md` (English), sharing the
  same RFC number;
- the two versions must stay semantically identical: when one gains a section or a conclusion,
  the other is updated in the same PR;
- review judges the design against the Chinese version and judges outside readability against
  the English version; the RFC only passes review when both pass;
- the `title` / `description` fields of the front matter use the language of their own file,
  while `Proposal Name`, `Start Date` and `RFC PR` stay identical across both.

## Which changes require an RFC

Any change that needs substantial design or implementation work generally deserves an RFC.
Typical examples:

- new public APIs, integration boundaries or extension mechanisms (for example a new Engine or a
  new `AgentEngine` capability contract);
- changes to the persisted format, recovery semantics or compatibility guarantees (for example a
  change of state ownership or of event delivery guarantees);
- changes to trust boundaries or permission enforcement points (for example exposing a class of
  external write operations as agent tools, or introducing a new credential-passing path);
- removal of shipped functionality;
- large refactors that alter the core architecture (for example splitting a crate, replacing the
  storage driver, adding a new class of Engine or Track).

**Extra requirement for this project**: contracts already defined by the specification
([docs/PROJECT_SPEC.md](../PROJECT_SPEC.md)) are implemented straight from the spec and need no
RFC; but the following changes require a reviewed RFC first:

- public interfaces, Ports or extension points the spec does not define yet;
- changes to the state machine, locks, approval tickets, side-effect ledger or recovery semantics
  in the spec (the RFC must include the spec revision, delivered in the same PR);
- introducing a new persisted format or changing existing recovery semantics;
- adding or replacing a technical choice (storage driver, Engine SDK, IPC mechanism).

The maintainers have the final say on whether an RFC is required; if a PR implements any of the
above without an RFC, maintainers may require one before review continues.

## Relationship with the spec: Discussion → RFC → implementation

[docs/PROJECT_SPEC.md](../PROJECT_SPEC.md) is the single source of truth for requirements, but it
is not the direct editing entry point for new feature designs. A design that has not been reviewed
must not be written into the spec first; otherwise readers cannot tell an approved baseline from a
proposal still under discussion. New capabilities follow this order:

1. **Discussion** (optional): converge on direction and open questions in a GitHub Discussion. A
   Discussion is not a design record and assigns no number.
2. **RFC PR**: write the converged decisions into a bilingual RFC. Whenever the RFC touches a
   contract the spec already defines (state machine, locks, approval tickets, side-effect ledger,
   recovery semantics) or adds a new phase, the spec revision **must ship in the same RFC PR**,
   not in a follow-up PR. Merging the RFC merges the spec update.
3. **Implementation PR**: implement per the spec and the RFC. Historical phase records (§18 and
   each phase's acceptance baseline) are never rewritten; new phases are appended.

The RFC keeps the decision context, trade-offs and detailed acceptance contract; the spec keeps
the merged current baseline and notes "introduced by RFC NNNN" in the relevant section.

## Before creating an RFC

- Opening a GitHub issue first to discuss the problem and collect early feedback is recommended.
  Such an issue aligns requirements; it is neither a prerequisite for the RFC nor its
  `Tracking Issue` (the latter is optional, see "Implementing an RFC").
- Present alternatives and trade-offs first; do not lock in a single implementation path up front.
- Keep the initial scope small enough to review and implement.

## RFC process

1. Fork this repository and create a branch from `main`.
2. Copy [`0000_example.md`](0000_example.md) to `0000-my-feature.md` and
   [`0000_example.en.md`](0000_example.en.md) to `0000-my-feature.en.md`, where `my-feature` is a
   descriptive name.
3. **Do not assign an RFC number before opening the PR**; the RFC number is the PR number.
4. Open the PR with both the Chinese and the English RFC document under `docs/rfcs/`.
5. After the PR exists, replace the `0000-` prefix of both file names with that PR number.
6. Build consensus through PR review and take feedback on board; submit revisions as incremental
   commits so the design history is preserved, updating both language versions each time.
7. After merge the RFC stays as a long-term design record; if an implementation issue exists, it
   may be linked to the RFC as an optional `Tracking Issue`.

## RFC index

- [0000_example.en.md](0000_example.en.md): RFC template.
- [0012-dual-engine.en.md](0012-dual-engine.en.md): Dual-engine adapters.
- [0093-operation-review.en.md](0093-operation-review.en.md): Operations Ledger human review and fail-closed closure.
- [0095-operation-review-and-reconciliation.en.md](0095-operation-review-and-reconciliation.en.md): Authenticated human review and read-only reconciliation of uncertain operations.
- [0229-phase19-zero-cost-signal-ingestion.en.md](0229-phase19-zero-cost-signal-ingestion.en.md): Phase 19 zero-cost directory and feed signal-ingestion contract.
- [246-phase20-notice-delivery-policy.en.md](246-phase20-notice-delivery-policy.en.md): Phase 20 quiet-by-default priority_score gating and crash-safe notice delivery contract.
- [0268-phase21-controlled-evolution.en.md](0268-phase21-controlled-evolution.en.md): Phase 21 controlled Skill/Tool/Core capability evolution contract.
- [0269-phase22-immutable-process-supervisor.en.md](0269-phase22-immutable-process-supervisor.en.md): Phase 22 immutable process supervisor and single bounded rollback contract.
- [0291-root-package-layout.en.md](0291-root-package-layout.en.md): Repository layout — the product package at the root; `crates/` only holds product crates that need isolation.
- [0293-product-rename-octog.en.md](0293-product-rename-octog.en.md): Product rename — one name, octog, for crates, binaries, environment variables, tokens and metrics; no alias for the old name.
- [0057-acp-session-confinement-and-readiness.en.md](0057-acp-session-confinement-and-readiness.en.md): ACP session confinement — mandatory `set_mode` and configuration isolation gate readiness, three new readiness failure categories, brain confinement as octog Permission Enforcement Point denial verified by a real-bridge probe (amends RFC 0006 §1.4 / §2.6 / §2.8).
- [0006-phase23-declarative-agent-orchestration.en.md](0006-phase23-declarative-agent-orchestration.en.md): Phase 23 proposal — agents declared by directory-level YAML, sub-agents as persisted child Tasks dispatched through the octog governance chain, accepted against `examples/polly` changed only on whitelisted keys.
- [0015-phase24-evaluation-harness.en.md](0015-phase24-evaluation-harness.en.md): Phase 24 proposal — a dev-only evaluation harness with regression datasets, deterministic L0/L1 graders, immutable provenance-bound evidence reports, and fail-closed outcome semantics.
- [0071-attempt-scoped-resource-locks.en.md](0071-attempt-scoped-resource-locks.en.md): Attempt-scoped resource-lock ownership, renewal, release, monitoring and migration contract.

Phase 9–17 phase boundaries no longer keep standalone RFCs: those boundaries are fully
captured by the Phase deliverables in spec §16 and by the source code, so the thin boundary
proposals were removed. Numbers of removed proposals are not reused.

## Public content and references

An RFC is a permanently public design record, so its motivation and every reference must be
reachable by readers outside the organization:

- **No external names**: customer, user, partner or internal project names must not appear —
  in the body, header fields, link text, examples or commit messages. Describe requirements in
  neutral terms.
- **No internal documents**: do not link intranet documents behind corporate SSO, private
  document ids, internal chat or ticket links. A source the reviewer cannot open cannot support a
  design based on it.
- **Public references only**: link public GitHub issues, PRs, RFCs or upstream public
  documentation. If the underlying requirement is not public, summarize the relevant part in
  Summary / Motivation instead of pointing at it.
- **Only template header fields**: `Proposal Name`, `Start Date`, `RFC PR`, plus the optional
  `Tracking Issue`. Do not invent requirement-source or business-catalogue fields; put extra
  provenance in the body or a public issue.

Before submitting, check for internal links with the command below (an empty result means pass):

```bash
git grep -n -E 'https?://[^ ]*(antfin|yuque|intranet)[^ ]*' -- docs
```

## Implementing an RFC

- Merging an RFC does not mean implementation is scheduled, assigned or complete.
- The RFC author is encouraged, but not required, to implement it.
- The RFC process requires no tracking issue; do not create issues only to advance an RFC (issues
  used to discuss requirements are not in this category, see "Before creating an RFC").
- If the design needs a substantial change, submit a follow-up PR or a new RFC; do not silently
  rewrite the implementation contract.

## Advice for writing a good RFC

- Write it in enough detail that someone other than the author can implement from it.
- State drawbacks, alternatives and compatibility risks explicitly.
- Be concrete about implementation details that affect public behaviour.
- Treat open questions as part of the design, not as something to fill in after review.

