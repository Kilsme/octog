-- Phase 23-C immutable review snapshots (RFC 0006 section 2.6 item 2, C-13 / C-15).
--
-- A snapshot pins the commit and diff digest a reviewer saw. A result is bound to exactly one
-- snapshot and is only applied while the implementer's worktree still matches it.
CREATE TABLE review_snapshots (
    snapshot_id        TEXT PRIMARY KEY,
    task_id            TEXT NOT NULL REFERENCES tasks(id),
    commit_sha         TEXT NOT NULL,
    diff_digest        TEXT NOT NULL,
    base_commit        TEXT NOT NULL,
    worktree_path      TEXT NOT NULL,
    implementer_vendor TEXT,
    created_at_millis  INTEGER NOT NULL
);

CREATE INDEX idx_review_snapshots_task ON review_snapshots(task_id, created_at_millis);

CREATE TABLE review_results (
    snapshot_id        TEXT PRIMARY KEY REFERENCES review_snapshots(snapshot_id),
    commit_sha         TEXT NOT NULL,
    diff_digest        TEXT NOT NULL,
    reviewer_engine_id TEXT NOT NULL,
    reviewer_vendor    TEXT,
    accepted           INTEGER NOT NULL CHECK (accepted IN (0, 1)),
    vendor_release_by  TEXT,
    created_at_millis  INTEGER NOT NULL
);
