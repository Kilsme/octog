-- Phase 23-C child worktree allocation (RFC 0006 section 2.6 item 1 / D6, C-09 / C-14).
--
-- One worktree per child Task, allocated by the dispatch layer and idempotent across restarts:
-- the same child always resolves to the same path and branch. The record is written only after
-- `git worktree add` succeeded; a crash between the Git call and this row leaves a Git worktree
-- without a record, which `ensure` reconciles by its recorded path on the next attempt.
CREATE TABLE child_worktrees (
    child_task_id      TEXT PRIMARY KEY REFERENCES tasks(id),
    path               TEXT NOT NULL,
    branch             TEXT NOT NULL,
    base_commit        TEXT NOT NULL,
    created_at_millis  INTEGER NOT NULL
);
