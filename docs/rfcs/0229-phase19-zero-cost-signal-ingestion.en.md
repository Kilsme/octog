---
title: "RFC 0229: Phase 19 — Zero-Cost Signal Ingestion"
description: "Phase 19 proposal: a deterministic directory and feed watcher that spends no model tokens."
---

English | [简体中文](0229-phase19-zero-cost-signal-ingestion.md)

- Proposal Name: `phase19_zero_cost_signal_ingestion`
- Start Date: 2026-12-18
- RFC PR: [octog/octog#229](https://github.com/octog/octog/pull/229)
- Tracking Issue: [octog/octog#219](https://github.com/octog/octog/issues/219)

# Summary

Phase 19 defines a deterministic local poller, `SignalMonitor`. On a fixed interval it observes
a controlled directory or an HTTPS feed, persists what changed as `ExternalSignal` rows, and then
stops. The whole path opens no Engine session, calls no model, calls no tool, sends no
notification and creates no Task, so its token usage is zero.

This RFC fixes the signal model, `SignalSourcePort`, the security boundary of the directory and
feed adapters, polling and cancellation semantics, the SQLite cursor and deduplication, and how
the Zero-Cost property is proven. A follow-up issue carries the implementation.

# Motivation

Users want the runtime to "notice" external change (a new file in a directory, a new feed item)
without spending model tokens on it, and without an unreviewed signal triggering an action.
Phase 19 separates noticing from understanding and acting: noticing is deterministic, auditable
and free of tokens; priority_score, quiet hours, notices and Task creation belong to Phase 20 and later.

Both sources take user-controlled input, so each has one boundary that must be closed:

- Directory: path and symlink escape, otherwise "watch this directory" becomes "read any file".
- Feed: SSRF, otherwise "subscribe to this URL" becomes "make the service reach the intranet or a
  cloud metadata endpoint".

# Guide-level explanation

Configuration declares signal sources. Each source has a stable `source_id`, a kind
(`directory` or `feed`) and kind-specific parameters. All sources are validated at startup; one
invalid source fails startup instead of running degraded.

`SignalMonitor` keeps one timer per source: it polls every 5 minutes by default, 10 seconds at
the minimum. One poll is "read the source's cursor → the adapter returns `Unchanged`, or a new
cursor plus entries → write the signals and advance the cursor in one write transaction". The
next timer only starts after a poll completes, so a slow request can never re-enter.

Seeing the same entry again (restart, a rewound cursor, two sources pointing at one file) does
not produce a second signal: the signal's unique key is source, entry identity and content digest.

On shutdown the cancellation token interrupts both the sleep and an in-flight HTTP request; an
uncommitted batch is discarded as a whole and the next start resumes from the last committed
cursor, so no half-applied state exists. Synchronous directory reads cannot be interrupted by the
token; the service only guarantees that it stops waiting at its existing shutdown deadline, see §4.

# Reference-level explanation

## 1. Signal model and port

The contract lives in `contracts/signals.rs` and uses only domain and primitive types (spec §4.6):

```rust
pub enum SignalSourceKind { Directory, Feed }

pub struct SignalSourceId(String);   // stable id from configuration, `[a-z0-9_-]{1,64}`
pub struct ExternalSignal {
    pub source_id: SignalSourceId,
    pub key: String,                 // stable entry identity within the source
    pub content_digest: [u8; 32],    // SHA-256 of the content bytes
    pub headline: String,            // human-readable summary, ≤ 512 bytes; no body
    pub observed_at_millis: i64,     // epoch millis of first observation
}

pub struct SourceCursor {
    pub value: String,               // opaque, source-defined cursor
    pub resume_after: Option<String>, // directory: where to continue after budget exhaustion
    pub validators: ConditionalValidators, // feed: ETag / Last-Modified; empty for directories
}

pub enum SourcePoll {
    Unchanged { cursor: SourceCursor, files: Vec<SignalFileState> },
    Changed { cursor: SourceCursor, entries: Vec<ExternalSignal>, budget_exhausted: bool, files: Vec<SignalFileState> },
}

#[async_trait]
pub trait SignalSourcePort: Send + Sync {
    async fn poll(&self, cursor: Option<&SourceCursor>) -> Result<SourcePoll, SignalSourceError>;
}
```

`SignalSourceError` is a classified error: `InvalidConfig`, `ForbiddenTarget` (escape / SSRF),
`TooLarge`, `Timeout`, `Transport`, `Malformed`, `Cancelled`. Budget exhaustion is not an error,
see §2. Control flow never depends on string matching.

Phase 19 does not persist entry bodies. How content enters a context (whether it is summarised,
whether the original file is read again) is decided by the Phase 20 RFC; this phase only
guarantees that "which content changed" is identified without duplicates.

## 2. Directory source

- Configuration: `root` (absolute path). At startup `root` is **opened without following a final
  symlink**; the handle is checked to be a directory that is not a symlink or reparse point, and
  that handle is kept as the traversal anchor for the whole lifetime. A failing open is
  `InvalidConfig`. Ancestors are not restricted because temporary directories on some systems live
  below a symlink. `root` is never re-opened by path after startup, so there is no window in which
  it can be replaced between the check and the open.
- **Check the type first, then open by handle**: for every entry the adapter first takes no-follow
  metadata relative to the parent directory handle (Unix: `fstatat(AT_SYMLINK_NOFOLLOW)`;
  Windows: an attribute query that does not resolve reparse points). Only an entry whose metadata
  says "regular file" is opened, again relative to the parent directory handle with no-follow
  semantics (Unix: `openat` + `O_NOFOLLOW | O_NONBLOCK`; Windows:
  `FILE_FLAG_OPEN_REPARSE_POINT`), and two things are then confirmed **on the opened handle**:
  it is still a regular file, and its file identity (Unix: device + inode; Windows: volume
  serial number + file index) equals the one from the first metadata check. Otherwise it is
  closed and counted as `skipped_special`. `O_NONBLOCK` has no effect on regular files but
  guarantees that `openat` cannot block even if the entry was swapped for a FIFO between the two
  checks. Windows has no FIFOs in the directory namespace, and reparse points to pipes or
  devices are rejected at the attribute query. An entry replaced by a symlink pointing outside
  the root fails at `openat` with `ELOOP`; an entry replaced by a different regular file is
  rejected by the identity mismatch, so a "swapped after the check" race is not exploitable.
- Only **regular files** are processed. Because special files are never opened and regular-file
  reads are size-capped, opening and reading cannot get stuck on a file type and the work is
  bounded; the time bound is qualified in §4.
- Budget: at most 10,000 files, 1 MiB per file and 64 MiB in total per poll; all three limits are
  configurable. A file above the per-file limit is counted as `skipped_too_large` and yields no
  signal. The budget bounds **the files actually read and hashed per poll**. When it is
  exhausted the poll returns `Changed { budget_exhausted: true, .. }`:
  the signals and file state of the processed files are committed, `cursor.resume_after` records
  the last processed relative path, and the next poll continues at the first entry sorted after
  it, instead of spending the budget on the head of the manifest every time.
  The continuation processes only the entries after that point and then clears `resume_after`;
  **the poll after the continuation is always a full scan from the beginning**.
- Enumeration has its own limits: at most 100,000 directory entries and a depth of 16 per poll,
  both configurable. Beyond them the poll ends with `TooLarge` and commits no state; otherwise a
  directory filled with empty files would make "bounded" true for reading but false for listing.
- Cursor: `value` is the SHA-256 of the current file manifest (sorted relative paths); SQLite
  additionally stores `(rel_path, mtime_millis, len, digest)` per file. One full scan recomputes
  the digest of every file it reads instead of trusting mtime + length, so "same mtime,
  different content" is always detected. `value` is used for cleanup only: after a full scan
  completes, rows of `signal_source_files` that are no longer in the manifest are deleted.
  Change detection never uses `value` to skip hashing, so an edit or a new file before the
  continuation point between two polls is not lost; it is only delayed until the next full scan
  reaches that file, bounded by one full scan (which may span several polls).
- The entry key is the relative path (`/`-separated, UTF-8). The first poll has no cursor, so
  every current non-empty file yields one signal as the baseline. Deleting a file produces no
  fact; when a file is recreated under the same name, an identical digest is deduplicated and a
  different digest yields a new signal. Empty files yield no signal.
- `headline` is the file name, truncated to 512 bytes.

## 3. Feed source

### 3.1 Protocol and format

- Only `https` URLs with a host are accepted; userinfo, fragments and ports other than 443 are
  rejected unless the port is given explicitly in configuration. `http` is always rejected.
- The only supported format is **JSON Feed 1.1** (`application/feed+json`, or
  `application/json` carrying that media type). Atom / RSS would require an XML parser dependency
  and its XML-specific attack surface such as entity expansion; this phase adds no dependency and
  leaves them to a separate RFC.
- The response body is capped at 1 MiB. A `Content-Length` above the cap is rejected with
  `TooLarge` before reading; without `Content-Length` the body is streamed and aborted at the cap.

### 3.2 SSRF boundary

- The client is built with `redirect(Policy::none())`, `no_proxy()` and `https_only(true)`. DNS
  resolution goes through a validating resolver injected with `dns_resolver`: it resolves first
  and then checks **every** returned address; if any address is invalid the whole resolution
  fails (it never "picks a valid one to connect to"). Connections use only validated addresses,
  so there is no validate-then-resolve-again race.
- An IP-literal host (including an IPv4-mapped IPv6 literal) never reaches the resolver, so
  configuration loading and every redirect hop apply the same rejection check to the literal
  directly; host names and IP literals share one `is_forbidden_address` decision, and the
  table-driven tests cover both.
- The address decision is an **allow list**, not a deny list; both spellings share one
  `is_allowed_address`:
  - IPv4: global unicast only; unspecified, loopback, private (10/8, 172.16/12, 192.168/16),
    link-local (169.254/16, which covers cloud metadata addresses), CGNAT (100.64/10),
    multicast, reserved and documentation / benchmarking ranges are rejected.
  - IPv6: global unicast inside `2000::/3` only, additionally rejecting transition and
    translation prefixes with an embedded IPv4 address: IPv4-mapped `::ffff:0:0/96`, NAT64
    `64:ff9b::/96` and `64:ff9b:1::/48`, 6to4 `2002::/16`, Teredo `2001::/32`, plus multicast,
    `::1`, `fc00::/7`, `fe80::/10` and the documentation range `2001:db8::/32`. A literal such
    as `[64:ff9b::a9fe:a9fe]`, which encodes the metadata address inside IPv6, is therefore
    rejected on every network, independent of whether NAT64 is deployed.
- Redirects are never followed automatically. A 3xx is followed manually for at most 3 hops; each
  `Location` is resolved to an absolute URL and then goes through the full protocol, host and DNS
  validation again; any failing hop is `ForbiddenTarget`. Conditional request headers are sent
  only when the URL is identical to the one the validators were saved for, never across origins.

### 3.3 Conditional requests and timeouts

- Each source persists `ETag` and `Last-Modified`; requests carry `If-None-Match` /
  `If-Modified-Since`. A `304` counts as `Unchanged` only for a request that **actually carried
  the conditional headers**; a `304` to a request without them violates HTTP semantics and is
  handled as `Malformed` without advancing the cursor.
- Validators are persisted together with the **canonical original URL** they belong to. If the
  configured URL differs from the persisted one at startup (an operator changed the address but
  kept the `source_id`), the old validators and body digest are dropped and one unconditional
  request is sent to the new address; otherwise an ETag from the old upstream would be sent to
  the new one, which might wrongly answer `304`.
- On `200` the new validators are saved. A source without validators falls back to comparing the
  response body digest; an unchanged digest is `Unchanged`.
- Each request (redirect hops and body reading included) has a total timeout of 8 seconds;
  `RequestBuilder::timeout` and the connect timeout are both 8 seconds. A timeout is `Timeout`,
  it is not retried, and the next poll tries again.

### 3.4 Entries

- The entry key is `id` first (JSON Feed requires `id` to be globally unique and stable), then
  `url`, then the SHA-256 of `content_html`/`content_text`; an entry with none of the three is
  counted as `skipped_no_identity`.
- `content_digest` is the SHA-256 of the canonically serialised entry object; editing the content
  of one `id` yields a new digest and therefore a new signal.
- `headline` is `title`, truncated to 512 bytes. Bodies never enter the signal and never enter logs.

## 4. Polling, re-entrancy and cancellation

`runtime/signal_monitor.rs`; the `WatcherTiming` configuration follows the constructor style of
`PublisherTiming`: the default `poll_interval` is 300 s; anything below 10 seconds, or zero,
returns `InvalidTiming` at construction and fails startup.

```text
loop {
    select! { _ = token.cancelled() => break, _ = sleep(interval) => {} }
    select! {
        _ = token.cancelled() => break,          // discard the uncommitted batch
        outcome = source.poll(cursor) => persist(outcome),
    }
}
```

The `select!` uses `biased;` with the cancellation branch first: when both branches are ready,
cancellation wins and the batch is discarded. The boundary is stated precisely: a batch is
guaranteed to be discarded only if cancellation is observed **before persistence starts**. Once
persistence starts, that `BEGIN IMMEDIATE` may complete before cancellation is seen. This is
harmless: signals and cursor commit atomically and the next start resumes from the committed
cursor without duplicates. This RFC does not promise "nothing is ever written after cancellation".

One task per source. The timer starts only after a poll completes, so one source never re-enters.
On cancellation an in-flight HTTP request is dropped with its future. Directory reads and hashing
are synchronous file IO; they run per file inside `spawn_blocking` and never block a runtime
worker thread. The watcher owns the `JoinHandle` of each blocking task: after cancellation it
schedules no further file and **awaits** the one task that is running, instead of dropping the
handle and letting it detach (Tokio does not abort a blocking task because its `JoinHandle` was
dropped). Because only regular files are allowed and a file is ≤ 1 MiB, that wait is bounded in
**work**, not in time: on a network or FUSE file system a synchronous read may hang, and
`spawn_blocking` is not aborted by the cancellation token. The watcher task is therefore subject
to the existing `ServiceLifecycle` shutdown deadline: past it the service applies the Phase 18
forced-stop semantics and returns `ShutdownTimeout` instead of waiting forever. The leftover
blocking thread writes no state: if the read eventually returns it ends after at most 1 MiB more;
if the file-system operation stays hung, the thread may remain blocked past the shutdown
deadline, which is the known boundary listed under Drawbacks. The uncommitted batch is discarded
with the poll. After cancellation no timer wakes any task again.

## 5. Persistence, cursor and deduplication

Migration `0010_signal_ingestion.sql`:

```sql
CREATE TABLE external_signals (
  source_id    TEXT NOT NULL,
  key          TEXT NOT NULL,
  content_digest BLOB NOT NULL,
  headline     TEXT NOT NULL,
  observed_at_millis INTEGER NOT NULL,
  cost_class  TEXT NOT NULL DEFAULT 'free' CHECK (cost_class = 'free'),
  PRIMARY KEY (source_id, key, content_digest)
) WITHOUT ROWID;

CREATE TABLE signal_source_state (
  source_id   TEXT PRIMARY KEY,
  cursor_value TEXT NOT NULL,
  etag         TEXT,
  last_modified TEXT,
  resume_after TEXT,
  feed_url     TEXT,
  body_digest  BLOB,
  last_polled_at_millis INTEGER NOT NULL
);

CREATE TABLE signal_source_files (
  source_id TEXT NOT NULL, rel_path TEXT NOT NULL,
  mtime_millis INTEGER NOT NULL, len INTEGER NOT NULL, digest BLOB NOT NULL,
  PRIMARY KEY (source_id, rel_path)
) WITHOUT ROWID;
```

The port `SignalRepository::commit_poll(source_id, signals, &SignalCommit)` inserts the signals
(`ON CONFLICT DO NOTHING`) and replaces the source and file state inside one `BEGIN IMMEDIATE`
transaction, returning the number of newly inserted rows. `resume_after` is written and cleared
with the cursor in the same transaction, so the continuation point survives a restart. Signals
Each commit owns one leg, `(previous resume point, new resume point]`; continuation cursors must strictly advance, or use `None` to finish. Only that leg's file rows are replaced, so a scan spanning multiple polls converges to the complete file table.
and cursor commit together:
after a restart either both are in effect or neither, so an acknowledged signal is never generated
twice and a written signal is never lost. All queries are run-time queries, `.sqlx/` stays empty,
as it has since Phase 4.

In Phase 19 `cost_class` only allows `free`; if Phase 20 introduces signal kinds that spend
tokens it must relax the constraint through a migration and may not write other values silently.

## 6. Dependencies

No new crate, `Cargo.lock` is unchanged and the `octog-archcheck` dependency allowlist is
unaffected. Two existing dependencies change their feature declarations (the Windows directory
exception is amendment A3 at the end of this document, which wins on conflict):

1. `net` on `tokio`: the validating resolver needs `tokio::net::lookup_host`. `cargo tree -e
   features` shows that the feature is **already** active in the product dependency graph through
   `sqlx-core` and `hyper-util`, so this only turns an implicit activation into an explicit
   declaration and adds no capability.
2. `fs` on `rustix` (Unix only): the directory adapter needs `openat` + `O_NOFOLLOW`; only
   `process` is enabled today. The Windows side uses the standard library's
   `FILE_FLAG_OPEN_REPARSE_POINT` and needs no new dependency.

Implementation clarification (octog/octog#48). The Unix directory source also needs
`rustix/std` for directory iteration, standard library paths and I/O error conversions.
The product declares it directly alongside `fs` so the standalone binary builds without
feature activation from tests. This enables the existing Unix implementation and adds
no crate, platform or filesystem operation.

The implementation PR must still note both feature changes in the Phase 19 row of spec §15.2.

Verified against the local `reqwest 0.12.28` sources: `redirect::Policy::none()`,
`ClientBuilder::{dns_resolver, no_proxy, https_only, connect_timeout}`, `RequestBuilder::timeout`,
`Response::{content_length, bytes_stream}` and `reqwest::dns::{Resolve, Name, Addrs, Resolving}`
are public API (checked on 2026-12-18).

## 7. Production wiring and observability

- When at least one source is configured, `build_persistent` constructs the `SignalMonitor` and
  attaches it through `ServiceLifecycle::with_task`; with zero sources no task is started.
- Logs contain only `source_id`, duration, per-class counters (`inserted` / `unchanged` /
  `skipped_*`) and the error class; never file content, feed bodies, the query part of a URL,
  credentials or sensitive paths.
- Routes, Tasks, Operations and the Outbox do not change because of a signal in Phase 19; a signal
  is only a new row in a table.

## 8. Test mapping (spec §17.19)

Planned test file `tests/phase19_signal_ingestion.rs`, using an injectable `WatcherTiming` and a
controllable clock, never waiting on production intervals:

| Spec case | Planned test |
| --- | --- |
| Poll defaults, 10-second minimum | `defaults_are_five_minutes`; `nine_seconds_is_rejected` |
| Slow request does not re-enter | `slow_source_is_not_polled_concurrently` (counter inside the source, max concurrency asserted as 1) |
| Cancellation | `cancel_during_poll_discards_the_batch`; `cancel_while_idle_exits_promptly` |
| Restart recovery | `restart_resumes_from_committed_cursor` (rebuild the watcher, assert neither duplicate nor missing rows) |
| Directory escape | `escape_via_symlink_outside_root_is_rejected`; `root_through_symlink_is_rejected` |
| Symlinks | `symlinked_entry_is_skipped`; `entry_swapped_for_symlink_after_check_is_rejected` (Unix, `cfg(unix)`) |
| Windows reparse points | `junction_entry_is_skipped` (`cfg(windows)`) |
| Special files | `fifo_entry_is_skipped_without_blocking` (`cfg(unix)`) |
| Oversized file | `oversized_file_is_skipped_without_signal` |
| Budget continuation | `budget_exhaustion_resumes_after_last_processed_file` |
| Change before the continuation point | `change_before_continuation_point_is_detected_on_next_full_pass` |
| Delete / recreate | `recreated_same_content_is_deduplicated`; `recreated_new_content_is_new_signal` |
| Same mtime, different content | `same_mtime_different_content_is_detected` |
| Feed 304 | `not_modified_is_unchanged` |
| Feed URL change | `changed_feed_url_drops_saved_validators` |
| 304 without conditional headers | `unconditional_304_is_malformed` |
| ETag update | `changed_etag_yields_entries` |
| Timeout | `slow_feed_times_out_without_retry` |
| Oversized response | `oversized_body_is_rejected` (including the streaming case without `Content-Length`) |
| Redirects | `redirect_is_revalidated_per_hop`; `redirect_to_private_host_is_rejected` |
| Intranet / metadata addresses, illegal protocol | table-driven cases for loopback, private, link-local, `169.254.169.254`, IPv4-mapped, NAT64 `[64:ff9b::a9fe:a9fe]`, 6to4, `http`, `file`, once via host name and once via IP literal |
| Duplicate input | `duplicate_input_yields_one_row`; `two_sources_same_file_yield_two_rows` |
| Zero-Cost | `watcher_never_touches_engine_or_tools` |

The Zero-Cost proof has two parts:

1. Behaviour: the composition root injects probe Engine / Router / Tool Registry implementations
   that record and panic on any call; after several polls the probes show zero calls, the row
   counts of `sessions`, `operations` and `outbox` are unchanged, and every
   `external_signals.cost_class` is `free`.
2. Structure: the `SignalMonitor` constructor takes only the signal sources, the
   `SignalRepository`, the timing and the clock. It has no engine, model provider or tool registry
   parameter, so no call path exists inside the module; the composition test builds the watcher
   through exactly that signature. The `use` list check is supporting evidence only, not proof.

# Drawbacks

- One full scan eventually re-hashes every eligible file; when a scan exceeds the per-poll budget
  it continues across polls, and the bytes read per poll are bounded by the total budget. The
  price buys determinism that does not depend on mtime.
- JSON Feed only: most existing feeds are RSS / Atom, so the first version can subscribe to a
  limited set.
- Opening by handle gives the directory adapter platform-specific branches (Unix `openat` /
  Windows reparse-point flag); both platform paths need their own tests.
- Enabling the `fs` feature of `rustix` adds a set of file-system calls on the Unix side, used only
  by the directory adapter.
- Content that returns to a previously seen digest (A → B → A) yields no new signal: the unique
  key treats "back to old content" as an already acknowledged signal. Phase 19 accepts this in
  exchange for strict deduplication.
- Hard links are not defended against: someone with write access to the watched directory who
  can read a file outside it can place a hard link to that file inside the directory. The file is
  then a file in the directory; this RFC's boundary is symlinks and reparse points, not a defence
  against write access to the directory.
- The exit guarantee is bounded in work, not in time, and relies on the service shutdown deadline
  as the backstop; a hung file-system operation may leave one thread blocked after shutdown (it
  writes no state). Local file systems are recommended.

# Rationale and alternatives

- **inotify / ReadDirectoryChangesW instead of polling**: rejected. The two platforms differ, and
  after lost events a full reconciliation is still needed; polling is simpler and easier to prove
  deterministic.
- **Detecting change by mtime + length**: rejected. The spec explicitly requires detecting "same
  mtime, different content".
- **Validating IPs after resolution and letting the client resolve again**: rejected. That leaves a
  race between validation and use; validation must happen inside the resolver.
- **Allowing up to N automatic redirects**: rejected. Redirects are the most common SSRF bypass,
  and per-hop validation is cheap.
- **Adding an XML parser dependency for Atom / RSS**: deferred. The benefit is clear, but it is a
  new dependency and a new class of attack surface, to be reviewed in its own RFC.
- **Storing entry bodies**: deferred. The Phase 19 consumer only needs "what changed"; digesting
  bodies and their DLP rules belong to Phase 20.

# Prior art

The polling loop, injectable timing and bounded exit of a background task follow the Phase 18
Outbox Publisher; SQLite write transactions follow the Phase 4 `BEGIN IMMEDIATE` rule; the
migration number continues after Phase 18.

# Unresolved questions

- Atom / RSS support: whether to add an XML parser dependency, and the matching entity-expansion
  defences.
- Conditional validators are stored per source; if one feed is configured under two `source_id`s,
  both request it independently. Sharing a cache for one upstream is outside this RFC.

# Future possibilities

Phase 20 defines priority_score, quiet hours and the Inbox on top of this contract; later RFCs may add
Atom / RSS, platform file-system events as an "wake early" hint for polling, and a read-only query
over signals.

# Amendments

The following amendments were added on 2026-12-18 after a multi-perspective review; where they
conflict with the text above, this section wins. Rationale and trade-offs are recorded in the
implementation PRs.

- **A1 (§1)** `SourcePoll::Unchanged` carries the cursor: `Unchanged { cursor }`. When a `200`
  leaves the body digest unchanged, the new validators must still be persistable, so `commit_poll`
  replaces the state row for both outcomes.
- **A2 (§2) Platform scope.** "Unix" means Linux and macOS; both use `openat` +
  `O_NOFOLLOW | O_NONBLOCK` through the `fs` calls of rustix, whose backend is `linux_raw` by
  default on Linux and libc on macOS (its `fs` calls carry `cfg(apple)`). Entry keys and the
  ordering of `resume_after` are compared by the UTF-8 bytes of the relative path, without locale
  ordering, case folding or normalisation. Signal identity is `(source_id, key, content_digest)`:
  a rename (including a case-only rename on a case-insensitive file system such as default APFS)
  changes `key`, so it is a new signal with a different primary key even when the content is
  unchanged; only a match on the whole primary key is deduplicated. A non-UTF-8 file name is
  skipped and counted as `skipped_non_utf8_name`; there is no
  lossy conversion.
- **A3 (§2, §6) Windows directory source.** The text above requires "open relative to the parent
  directory handle and compare volume serial number and file index", but the Rust 1.95 standard
  library has no open relative to a directory handle on Windows, and `file_index` /
  `volume_serial_number` are still unstable (`windows_by_handle`); it cannot be done with std.
  `windows-sys` exposes the required low-level Win32 APIs, but calling those FFI functions requires
  `unsafe` blocks, and this repository forbids `unsafe` in application code, so the calls must sit
  behind an audited safe abstraction. The Windows side therefore uses an audited, capability-based
  directory abstraction that offers handle-relative opening, no-follow semantics and file identity
  without callers writing `unsafe`. The `cap-std 4.0.3` spike proved that directory capability
  confinement is not the rejection of every reparse point and that file identity is not exposed by
  its safe public interface, so it is not selected. A follow-up spike on 2026-12-18 accepts
  `cap-primitives = "=4.0.3"` as the only Windows-only direct dependency: `open_ambient_dir` opens
  the resolved ancestors, `stat(..., FollowSymlinks::No)` and
  `open_dir_nofollow` / `open(..., OpenOptions::_cap_fs_ext_follow(FollowSymlinks::No))` always
  operate relative to a directory handle, `Metadata::from_file` reads metadata from the opened
  handle, and `_WindowsByHandle::{volume_serial_number, file_index}` provides safe identity reads.
  The implementation also checks `FILE_ATTRIBUTE_REPARSE_POINT` explicitly and repeats the
  handle-relative no-follow inspection after an open failure, distinguishing an entry replacement
  from a real I/O failure. Callers contain no `unsafe`; the version is pinned exactly because the
  two extension entry points are `doc(hidden)` in the dependency, so an upgrade must repeat this
  section's spike and the A10 cases.
  The pinned `read_base_dir` recovers a path from the directory handle and removes the `\\?\`
  prefix; for a UNC handle that conversion produces an invalid `UNC\...` path, so the
  implementation explicitly rejects UNC and verbatim UNC roots with `InvalidConfig` at startup
  instead of hiding the dependency limitation behind a runtime `Transport`. A dependency upgrade
  must re-verify this boundary and must not claim UNC support until the listing implementation is
  fixed. Real Windows tests demonstrate all three capabilities:
  handle-relative opening, rejection of a substituted reparse point, and acceptance or rejection
  of volume serial number plus file index identity. macOS runtime evidence remains separate under
  A11 and is unchanged by the Windows implementation. This is the only exception
  to "no new crate": one **Windows-only** direct dependency may be added, and the same PR must
  update the root `phase`, `PHASE_SCOPES`, the allow / deny fixtures and spec §15.2.
  Before that abstraction landed, a directory source on Windows failed at startup with
  `InvalidConfig`; this amendment replaces that interim state with the real implementation.
  Windows acceptance must include the A10 cases and local runtime evidence, not compilation alone.
- **A4 (§3.3) Timeout scope.** The 8 seconds are one deadline for the **whole redirect chain plus
  body reading** (an outer `tokio::time::timeout`); the per-hop `RequestBuilder::timeout` and the
  connect timeout are backstops.
- **A5 (§3.3, §4) Persistently failing source.** Retry at the configured interval, with no backoff
  and no parking; keep the last committed state and record only the error class each time. This
  matches the fixed polling model and adds no state machine.
- **A6 (§5) Source reconfiguration.** `signal_source_state` gains `kind` and `root` columns. The
  "canonical root" is defined as: resolve the ancestor path components only (lexical normalisation
  plus resolution of symlinks on ancestors) and **keep the final component** for the no-follow open
  check of §2; when the final component is a symlink or reparse point it is rejected with
  `InvalidConfig` before the root identity is persisted. The persisted and compared string is
  exactly the absolute path text produced by that computation (ancestors resolved, lexically
  normalised, final component kept); no path is recovered from the directory handle, and there is
  no case folding or Unicode normalisation. It is recomputed with the same rule on every start,
  and no device / inode is stored. Column types and constraints: `kind TEXT NOT NULL CHECK (kind
  IN ('directory', 'feed'))` and `root TEXT` (required for directory sources, NULL for feed
  sources; the feed URL stays in the existing `feed_url` column). When the configured kind,
  canonical root or feed URL differs from the
  persisted value at startup, the cursor, validators, body digest, `resume_after` and the file rows
  of that source are cleared and the source starts a fresh baseline scan. This resets polling state
  only: existing rows in `external_signals` are kept, `source_id` is unchanged, so a signal whose
  primary key `(source_id, key, content_digest)` already exists is still deduplicated and not
  written again; re-emitting the same content requires a new `source_id`.
- **A7 (§7) Configuration surface.** The configuration file gains `[[signal_sources]]` with `id`,
  `kind`, kind-specific parameters and per-source limits; `id` must match `[a-z0-9_-]{1,64}` and be
  unique. A startup error names the `id` and the field, never the field value (paths and URLs may
  be sensitive). The executable reads a UTF-8 TOML file containing only these entries from the
  path named by `OCTOG_SIGNAL_SOURCES_FILE`. An unset variable configures no sources; read,
  UTF-8, and parse failures fail startup, and file-read errors omit the path.
- **A7a (§7) Configuration schema.** Each table entry has exactly these fields; no others exist:
  - Common: `id` (string, `[a-z0-9_-]{1,64}`, unique) and `kind` (`"directory"` or `"feed"`).
  - `kind = "directory"`: `root` (absolute path) is required; the optional limits are positive
    integers defaulting to the values of §2: `max_files_per_poll = 10000`,
    `max_file_bytes = 1048576`, `max_total_bytes = 67108864`,
    `max_dir_entries_per_poll = 100000`, `max_depth = 16` (range `1..=64`).
  - `kind = "feed"`: `feed_url` (validated per §3.3) is required; optional
    `max_body_bytes = 1048576` (positive integer).
  - The polling interval is not per source: the global `WatcherTiming.poll_interval` (§4) applies.
  - A field inapplicable to the selected `kind` (e.g. `root` on a feed source), an unknown
    field, a missing required field or an out-of-range value is rejected at startup with an error
    naming the `id` and the field.
- **A8 (§7) Sanitisation.** `headline` is processed in a fixed order so that tests are
  deterministic: first complete ECMA-48 terminal control sequences are removed, each recognised by
  its own termination rule: CSI ends with a final byte in `0x40–0x7E`; OSC ends with ST (BEL is
  additionally accepted as an OSC terminator for compatibility with common terminals, an explicit
  compatibility extension and not an ECMA-48 requirement); DCS, SOS, PM and APC end with ST only;
  every other `ESC` sequence (`ESC Fe` and `ESC nF` with intermediate bytes, e.g. `ESC c`,
  `ESC ( B`) is consumed through its final byte in `0x30–0x7E`, never stripped of `ESC` alone
  leaving the suffix behind; introducers are accepted both in 7-bit form (`ESC [`,
  `ESC ]`, …) and in 8-bit C1 form (the decoded `U+0080–U+009F`); a sequence still unterminated at
  the end of the string is removed together with its introducer. Then every remaining character in
  General Category `Cc`, `Zl` or `Zp` is removed, and finally the result is truncated to 512 bytes
  on a UTF-8 boundary (no code point is split). Logs contain only the validated `id`, duration,
  typed counters and the error class, consistent with §7.
- **A9 (§3.4) Digest algorithm.** The feed entry digest uses the repository's existing Canonical
  JSON (`kernel/json_digest`) over the complete entry object; no arbitrary serialisation is hashed.
- **A10 (§8) Added tests.** `unchanged_response_persists_new_validators`,
  `root_or_kind_change_resets_state`, `case_only_rename_is_a_new_signal_if_key_differs`
  (`cfg(target_os = "macos")`, relying on the case-insensitivity of default APFS),
  `non_utf8_name_is_skipped`,
  `whole_redirect_chain_exceeds_deadline_is_timeout`,
  `failing_source_retries_at_fixed_interval`. The Windows abstraction has landed and must pass
  `windows_opens_relative_to_root_handle`,
  `windows_reparse_point_substituted_after_stat_is_rejected`,
  `windows_file_replaced_between_stat_and_open_is_rejected`,
  `windows_unchanged_volume_serial_and_file_index_is_accepted` and
  `windows_changed_volume_serial_or_file_index_is_rejected`,
  `windows_parent_reparse_point_substituted_after_enumeration_is_skipped`,
  `opened_external_regular_target_is_rejected_by_identity` and
  `unc_roots_are_rejected_before_open`
  (all `cfg(target_os = "windows")`), plus the existing Windows directory traversal cases of the
  §8 table (including `junction_entry_is_skipped`). The former
  `windows_directory_source_is_invalid_config_until_supported` transitional assertion no longer
  represents current Windows behaviour; the cases count towards acceptance only after a real
  Windows run passes.
- **A11 (§8) Platform evidence.** The CI test job of an ordinary pull request runs on Ubuntu only;
  macOS evidence comes from a manually triggered `workflow_dispatch` (input
  `runner = macos-latest`) and the acceptance record links that run; Windows is not in CI, so its
  evidence comes from a local run and is labelled as such. A platform that was not run is `NOT_RUN`
  and must not be reported as PASS.
- **A12 (§6)** "No new crate" is broken only by the Windows exception in A3.
 - **A12 (§6)** "No new crate" is broken only by the Windows exception in A3.
 - **A13 (§1, §2, §5)** Both `SourcePoll` variants carry `files`; file rows are reconciled per poll leg, continuation cursors must strictly advance, and the commit contract is `SignalCommit` with `commit_poll(source_id, signals, &SignalCommit)`.
