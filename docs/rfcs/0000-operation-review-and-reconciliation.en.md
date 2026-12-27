---
title: "RFC 0000: Human review and read-only reconciliation of uncertain operations"
description: "Define who can resolve an uncertain side effect, what evidence is sufficient and when a task must stay suspended."
---

English | [简体中文](0000-operation-review-and-reconciliation.md)

- Proposal Name: `operation_review_and_reconciliation`
- Start Date: 2026-12-27
- RFC PR: [octog/octog#0000](https://github.com/octog/octog/pull/0000)
- Tracking Issue: [octog/octog#88](https://github.com/octog/octog/issues/88)

# Summary

A missing result leaves two questions. Did the external action take effect, and can the Task
safely resume? The accompanying fix to the existing review transaction checks other operations
on the same Task before it records a decision. It does not resolve multiple open operations.

This RFC proposes two future capabilities. Part A lets an authorized operator submit evidence
through a trusted host. Part B permits a bounded read-only check when a tool can prove the
original external request and its outcome. Neither capability is implemented in this PR.

Each part uses the acceptance IDs of its own issue. Merge this RFC and approve the revised
criteria for each issue before implementing that part. Part B also requires the merged Part A
implementation and a separately reviewed and delivered transactional check described in B.3.

## A. Authenticated review through a trusted host

Tracking issue [octog/octog#89](https://github.com/octog/octog/issues/89)

### Summary

An authenticated, authorized operator could submit one human review through a trusted host.
The host verifies identity and evidence. The existing octog transaction records the decision
and transitions the Task. The standalone service rejects HTTP reviews without a host grant.
Review this part together with the [specification](../PROJECT_SPEC.md) §11.4.1.

### Motivation

A process can exit after an external action succeeds but before the result is recorded.
Startup recovery marks the Operation `Unknown` and suspends its Task for review. The existing
`OperationReviewHostService` has no HTTP caller. The existing trusted-host routes receive only
an authorization decision and cannot identify a reviewer.
[octog/octog#88](https://github.com/octog/octog/issues/88) requires traceable decisions backed
by evidence and forbids replay of the original operation.

### Guide-level explanation

The operator checks the external result in the host, selects a target and submits a registered
evidence reference. In this example, the host confirms the reference identifies a receipt
proving this operation succeeded.

```http
POST /api/operations/op-17/review HTTP/1.1
Content-Type: application/json

{"outcome":"ConfirmedSuccess","evidence_type":"ReadOnlyExternalQuery","evidence_ref":"ev-93f61c78d4814896b7e6702a92a2bce1"}
```

The host attaches authorization in process. Sending these bytes directly to the default
standalone service yields `401`. A committed review returns `204` with an empty body. A repeat
returns `409` without revealing the original review. All three decisions preserve
`operations.status = Unknown` and the original execution timestamps. Review time is separate.

| `outcome` stored in `review_status` | Task moves from `NeedsHumanCheck` to | Meaning |
| --- | --- | --- |
| `ConfirmedSuccess` | `Queued` | Normal Scheduler revalidation applies. No automatic replay. |
| `ConfirmedFailure` | `Cancelled` | Evidence confirms failure. |
| `ManuallyClosed` | `Cancelled` | The operator ends the investigation without inferring the external result. |

### Reference-level explanation

#### Host and service boundary

1. Register the route on the main Router assembled by `build_persistent`. A host-specific
   assembly entry in `bootstrap/composition_root.rs` can supply authentication and evidence
   policies scoped to this route. Serve the original `ServiceLifecycle` so its background
   tasks also run. The host authenticates each request against its own credential source,
   authorizes review of the target and injects a typed request extension with the permitted
   `operation_id`, a sanitized `reviewer` and a unique host-generated `review_id`. It supplies
   a trusted clock and validates evidence. Never derive identity from client JSON, query
   parameters, ordinary request headers or a global authorization switch.
2. Route middleware checks the context, identity and target binding before body extraction or
   storage access. Missing authentication, insufficient permissions, a missing identity or a
   mismatched target all yield `401`. The default standalone service has no such context.
   Preserve other routes' authorization policies. Add no login, session, CSRF mechanism or
   configuration. Hosts using browser sessions own CSRF protection.
3. Require exactly the three fields in the example. Reject extra fields, query parameters,
   nulls and unknown enum values. Use an internal read-only Port to resolve `task_id`,
   `attempt_id`, `tool_name` and `args_hash` by Operation ID. A missing target yields `404`.
   No public read API or reliance on a nullable idempotency key is required.
4. The host verifies that a digest or controlled reference for `ReadOnlyExternalQuery`,
   `IdempotentResultQuery` or `HumanVoucher` corresponds to the target, evidence class and
   decision. A human voucher must bind all four fields above. Syntax alone cannot prove this.
   Reject unverifiable evidence, raw responses, credentials, sensitive paths and model output.
   Apply `OperationReviewRequest::validate` to require nonblank identifiers, identity and
   reference of at most 512 bytes each and a nonnegative epoch millisecond timestamp that fits
   in `i64`. Preserve the validated reference verbatim.
5. Inject a typed call boundary in `bootstrap/composition_root.rs` alone to reach
   `OperationReviewHostService::submit`. Keep runtime imports out of the HTTP Adapter and SQL
   inside `adapters/storage/`. Leave `main.rs` unchanged. Add no dependency, migration or
   external write.

#### Transaction and errors

`OperationReviewRepository::submit` is the only write path. The internal lookup supplies
request data only. In one `BEGIN IMMEDIATE`, recheck ownership, target state
`Unknown + Unreviewed`, Task state `NeedsHumanCheck` and the legal FSM edge. Reject the entire
review if the Task has another `Executing` or unreviewed `Unknown` Operation. Requeue also
requires every other `Unknown` on that Task to have a `ConfirmedSuccess` review. Verify this
transaction guard separately before rollout. An HTTP preflight cannot enforce it. A decision
covering multiple operations requires separate review.

Commit or roll back the conditional update, one appended review, Task transition, audit event,
`task.operation_review` Outbox row, removal of the Task's tickets and approvals, and release
of the owning Attempt's locks together. Preserve other Attempts' locks. After rollback the
same review ID may be retried. After commit even a new ID cannot review the operation again.
The request starts no tool, worker or workspace and changes no approval or ticket lifetime.

Return only a stable `error` code on failure. Map typed errors without parsing error text.

| HTTP | `error` | Cause |
| --- | --- | --- |
| 401 | `unauthorized` | No valid host grant |
| 404 | `not_found` | Authorized lookup found no target |
| 409 | `review_conflict` | Duplicate, state or ownership conflict, or another unresolved operation |
| 422 | `invalid_request` | Invalid request or evidence |
| 503 | `service_unavailable` | Storage, host verification service or trusted clock unavailable |

The review table, events and Outbox may carry the sanitized identity and verified reference.
Keep references, evidence bodies, credentials and underlying error details out of logs and
error responses. To revoke HTTP review access, stop injecting host grants. Keep committed facts intact.

#### Proposed acceptance and prerequisites

Revise and reapprove the contract for [octog/octog#89](https://github.com/octog/octog/issues/89)
using the following matrix. Use temporary SQLite and the real composition entry. Record each
result, command and executed test count at the final commit.

| Rows | Observable results |
| --- | --- |
| A-01, A-02 | All three decisions follow the table above. After startup verify locks, tickets and approvals exist, then check cleanup and exactly one review, event and Outbox row. |
| A-03, A-04 | Cover missing fields, bad enums, blanks, 512/513 bytes, forged references, wrong state and absent targets. Compare table contents before and after each rejection. |
| A-05, A-08 | Existing routes, workspace tests, formatting, standalone binary check, Clippy, architecture and isolation gates pass. Lockfile unchanged. |
| A-06, A-10 | No new configuration or list API. Lookup targets one operation and the transaction guard is scoped to its Task. |
| A-07 | Submit anonymously using only the main Router interface already available on base. Expect 404/405 on base and 401 on head. A compile failure proves nothing about routing. |
| A-09, A-11 | Concurrent and repeated submissions succeed once. Inject a pre-commit failure and check full rollback. Reject all three decisions if the Task has another `Executing` or `Unknown + Unreviewed` operation. |
| A-12 | Missing grant, forged headers, target mismatch and unauthorized malformed bodies all yield 401 with zero lookups and writes. With a grant, reject identity fields in JSON and record only the injected identity on valid requests. |

Host injection tests establish protected in-process access only. Report default binary denial,
real proxy and identity provider verification separately. The tests cannot establish
authenticated write access in the standalone service.

### Drawbacks

The host must verify identities and evidence. Each review adds an internal lookup. Tasks with
multiple unresolved operations still need a follow-up design.

### Rationale and alternatives

A library-only interface leaves HTTP operators without an entry point. Trusting a client's
claimed identity breaks audit attribution. Implementing login in octog expands credential
handling. Reusing the transaction keeps concurrency control and rollback together.

### Prior art

[RFC 0093](0093-operation-review.en.md) anticipates an authenticated workflow. This proposal
uses spec §11.4, §17.8, §17.9 and existing repository tests to resolve contradictory wording in
that RFC about execution fact changes and Task state after failure. Authorization ordering
follows the trusted-host retention orchestration routes.

### Unresolved questions

Before merge confirm that host injection satisfies A-12 and that default denial in the
standalone service meets the delivery boundary. Before implementation revise the execution
state expectations in A-01 and A-02, approve internal lookup and its file scope and confirm
the cross-operation transaction guard is in place. Direct operator authentication in the
standalone binary would require a separate design and approval.

### Future possibilities

Part B covers read-only checks. An operation query interface, multi-operation decisions
and standalone authentication integration are outside this proposal.

## B. Read-only reconciliation after startup

Tracking issue [octog/octog#90](https://github.com/octog/octog/issues/90)

### Summary

This proposal adds one bounded pass of read-only checks after startup for
[octog/octog#88](https://github.com/octog/octog/issues/88). The system may submit a review
only when external evidence proves the outcome. All other cases stay with the operator.
The first implementation would use scripted adapters only. Implementation requires the
merged implementation PR for [octog/octog#89](https://github.com/octog/octog/issues/89),
approval and merge of this RFC, and an approved tracking issue with matching acceptance
criteria. This document describes a proposal awaiting review.

### Motivation and example

A process might exit after a publish request arrives but before it records the result.
Startup reconciliation first moves `Executing` to `Unknown` and suspends the Task in
`NeedsHumanCheck`. If the tool sent a durable external correlation key with the request,
a verifier can look it up in the original account. A unique final receipt proving publication
can establish success. An empty search page cannot establish that publication never happened.
The verifier must never invoke the publishing tool again.

### Reference-level explanation

#### 1. Declarations and candidates

- A trusted host declares one verifier ID per normalized tool name in `ToolGovernance`.
  Only `composition_root.rs` resolves bindings against a trusted registry. Reject duplicate,
  ambiguous or unresolved declarations at assembly. The default registry is empty.
  Part B adds no YAML fields, global switch, HTTP endpoint, dependency, migration or business ledger.
- Add a read-only candidate Port and `SideEffectVerifier` in `contracts/`. The former returns
  candidates for the specified bindings and limit. The latter accepts one lookup and returns
  structured evidence or a classified error. Signatures use only domain types and primitives.
  `adapters/storage/` owns the SQLite projection. `runtime/` decides whether evidence suffices.
  The verifier receives no interface for writes, tool execution, workspace access or review submission.
- After the existing startup transaction commits and before serving requests, select at most
  32 candidates in ascending `(created_at, id)` order, including unresolved records from earlier
  boots. A candidate must be the Task's only unresolved operation, in `Unknown + Unreviewed`,
  and the sole reason for suspension. Other definitive outcomes such as `Succeeded` are allowed.
  Exclude any other `Executing`, `Unknown` or pending operation, prior reviews that prevent
  safe requeue, other suspension causes, subtask orchestration anomalies and the separate
  `notice_operations` ledger. Excluded and excess cases remain with operators. Failure of
  the original startup reconciliation still prevents startup.
- Bind each lookup to the original account, target, tool and external key sent with the
  original request. Correlate it with `operation_id`, `task_id`, `attempt_id` and `args_hash`.
  Local IDs, an argument digest or an `idempotency_key` with no proof of transmission cannot
  establish this binding alone. Skip queries without a trusted binding or declaration.
  General tool calls may lack keys today. Never infer keys from arguments or invent them for
  old records. Scripted fixtures supply the original binding explicitly.

#### 2. One pass and the evidence decision

Only the candidate snapshot is selected before serving requests. Register the lookup pass
through `ServiceLifecycle::with_task`. When `ServiceLifecycle::serve` starts the task, queries
may race with HTTP reviews. Allow at most 32 lookups per boot, 4 concurrent lookups and one
lookup per `operation_id`. Use a monotonic clock.
The earlier deadline wins between 2 seconds per lookup and 10 seconds for the pass.
Deduplicate and charge the budget before dispatch. Forbid retries, redirects and follow-up
page requests. Hold no database transaction across a lookup. On deadline or service
cancellation, stop dispatch, cancel and drain outstanding queries and discard late results.
Start no new submission after the deadline. An existing transaction must commit or roll back atomically.

Validate authorization scope, original request binding, response structure, query health,
complete coverage and finality independently. The adapter checks external IDs and provenance.
The runtime applies the rules below. An external claim alone carries no authority.

| Evidence | Review outcome | Task after commit |
| --- | --- | --- |
| A single final success receipt tied precisely to the original operation | `ConfirmedSuccess` | `Queued` for Scheduler revalidation |
| An authoritative, exact lookup explicitly proves the key never took effect, covers the entire operation window, passes the visibility delay and rules out processing, expiry, deletion and late effects | `ConfirmedFailure` | `Cancelled` |
| Anything else | No submission | Remain in `NeedsHumanCheck` for human review |

Timeouts, 401/403, 5xx, CAPTCHA, malformed responses, empty lists, truncation, selector
failures, ambiguous matches and unverified IDs fall in the third row. A bare 404, zero matches
or error text cannot establish absence. Emit one sanitized diagnostic per failed or inconclusive
lookup with only the operation ID, verifier ID and verdict category. The diagnostic creates no
review row and carries no durability guarantee. Never log credentials, correlation keys,
raw evidence or external responses.

#### 3. Review transaction and recovery

The trusted host assigns a reserved sanitized system identity to the verifier. External
responses cannot choose it. Generate a unique review ID, an epoch-millisecond timestamp
and an unguessable controlled evidence reference. Fix the type to `ReadOnlyExternalQuery`.
Use `OperationReviewHostService::submit` to validate and delegate once to
`OperationReviewRepository::submit`. Preserve the single `BEGIN IMMEDIATE` transaction
for the review record, `review_status`, Task transition, audit, Outbox and resource cleanup.
Every outcome preserves `operations.status = Unknown` and the original `completed_at`.
The system must never submit `ManuallyClosed`.

A candidate snapshot confers no authority to submit. The accompanying fix checks for other
`Executing` and unreviewed `Unknown` operations in the transaction and restricts requeue.
It cannot prove why the Task is suspended. Unlike Part A, automatic submission must exclude
even another `Unknown` with a successful review.

Before Part B can ship, a separate change must establish and recheck ownership, the original
external binding, review status, the sole unresolved operation and the sole reason for suspension
inside the transaction. Durable evidence must distinguish an isolated interruption from
concurrent orchestration or approval blockers. Keep the Task suspended if proof is unavailable.
Review and deliver these checks and any new persisted fields separately. Part B must reuse
the guarded `submit` without further changes to it, the FSM, Scheduler or ledger rules.

When manual and system submissions race, the first valid commit wins. The loser discards
stale results without retry. A crash before commit allows another read-only lookup on the
next boot. Exclude committed reviews from future queries. If later execution progress becomes
uncertain, spec §12.2 still applies. Automatic replay is forbidden on every path.

### Acceptance plan

Use temporary SQLite, a controlled clock, scripted verifiers and the original persistent
`ServiceLifecycle::serve`. Exercising a Router in isolation cannot test the background pass.
Assert zero replays of the external write in every scenario. This table proposes
amendments to the tracking issue. A-01 and A-02 check `review_status` per spec §11.4
and require approval of the revised expectations first.

| ID | Input and observable result |
| --- | --- |
| A-01 | A unique success receipt leaves the original status `Unknown`, records one `ConfirmedSuccess` review, one audit event and one Outbox row, and returns the Task to `Queued`. |
| A-02 | Authoritative final proof of absence preserves `Unknown`, records one `ConfirmedFailure` review and moves the Task to `Cancelled`. Check identity, evidence and cleanup for both verdicts. |
| A-03 | Inject timeout, 5xx, 401/403, CAPTCHA and malformed responses separately. Zero reviews, unchanged state and one sanitized diagnostic per query. |
| A-04 | Empty list, truncation, selector failure, visibility lag or expired data. Same expectations as A-03. |
| A-05 | No declaration, missing binding, several unresolved operations or another blocker. Zero queries and reviews, with human handling preserved. An additional definitive `Succeeded` row permits A-01. |
| A-06 | Declare one tool in temporary assembly. Start the service and observe only that tool being queried. Reject conflicting or unknown bindings. |
| A-07 | With shared fixtures and assertions, the base fails because it produced no review and the implementation passes. Misclassifying query failures or incomplete pages as absence must break A-03 and A-04. Compilation failure does not count. |
| A-08 | Architecture, Port purity, Clippy and repository gates pass. Lockfile and dependencies remain unchanged. |
| A-09 | Crash after lookup before submission, close all connections and restart from the same database. At most one query per boot and one review overall. Cover restart after commit, human races and rollback. |
| A-10 | Use 31/32/33 candidates and 3/4/5 concurrent requests to measure actual peak and total. Test before, at and after the 2-second and 10-second deadlines, cancellation, late results and task cleanup. |
| A-11 | Duplicate candidates trigger one lookup per pass. Resubmission with the same or a new review ID after commit is rejected without duplicate audit or cleanup. |
| A-12 | A negative compilation test confirms no write method on the read-only Port. Forged IDs, cross-account responses and multiple matches yield no review. Scripts cannot prove real platforms are read-only. |

### Drawbacks, alternatives and prior art

Manual review remains appropriate for tools without external correlation. A global lookup
policy lacks per-tool authorization and evidence rules. Fixed limits may leave later candidates
waiting indefinitely for manual review. Reuse the [RFC 0093](0093-operation-review.en.md)
review transaction and preserve execution facts separately from review outcomes per the
[specification](../PROJECT_SPEC.md). Removing bindings disables future lookups and preserves
audits. Withdrawing HTTP grants alone leaves those bindings in place.

### Open questions and future possibilities

Before RFC merge, agree on the acceptance amendments and the plan for the prerequisite
transaction check. Real adapters, browser lookups, durable cursors and live timeout triggers require separate review.
Real adapters must demonstrate read-only transport, fixed destinations and query-only
credentials from existing secret handling. This slice uses no real credentials or external network.
