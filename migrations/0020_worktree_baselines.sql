-- Phase 23-C worktree baselines for the Drift Check (RFC 0006 section 2.6 item 4, C-14).
--
-- Written once per dispatch, after the worktree exists and before the worker runs. A later
-- Drift Check compares the worktree against this row: an uncommitted edit, or a commit made
-- while the child ran no governed tool, is an unledgered change.
CREATE TABLE worktree_baselines (
    task_id            TEXT PRIMARY KEY REFERENCES tasks(id),
    head               TEXT NOT NULL,
    state_hash         TEXT NOT NULL,
    operation_count    INTEGER NOT NULL,
    recorded_at_millis INTEGER NOT NULL
);
