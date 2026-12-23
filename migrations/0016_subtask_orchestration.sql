-- Phase 23-C child-Task orchestration (RFC 0006 section 2.1-2.4).
--
-- Every table is new: the existing tasks / operations / attempts tables keep their columns and
-- constraints, and the orchestration rows reference them by id.

-- Child-Task lineage (RFC D2). The unique slot is (parent_task_id, title); `agent` is an
-- attribute of the child Task and an addressing filter, not part of the key. A second
-- sys_session_send with the same (parent, title) is a new Attempt of the same child Task.
CREATE TABLE subtasks (
    task_id            TEXT PRIMARY KEY REFERENCES tasks(id),
    parent_task_id     TEXT NOT NULL REFERENCES tasks(id),
    parent_attempt_id  TEXT NOT NULL REFERENCES attempts(id),
    root_task_id       TEXT NOT NULL REFERENCES tasks(id),
    title              TEXT NOT NULL CHECK (length(trim(title)) > 0),
    agent              TEXT NOT NULL,
    purpose            TEXT NOT NULL CHECK (purpose IN ('implement', 'review', 'explore', 'search')),
    snapshot_hash      TEXT NOT NULL,
    prompt             TEXT NOT NULL DEFAULT '',
    created_at_millis  INTEGER NOT NULL,
    UNIQUE (parent_task_id, title)
);

CREATE INDEX idx_subtasks_parent ON subtasks(parent_task_id);
CREATE INDEX idx_subtasks_root ON subtasks(root_task_id);

-- Monotonic per-parent-Task sequence (RFC section 3.3 causal order). Every orchestration write
-- of one parent takes the next value inside the same BEGIN IMMEDIATE transaction, so a reader
-- observing seq N has already observed every write up to N.
CREATE TABLE orchestration_seq (
    parent_task_id TEXT PRIMARY KEY REFERENCES tasks(id),
    last_seq       INTEGER NOT NULL DEFAULT 0
);

-- Dispatch side effect (RFC section 2.2): the operations row is created Executing in the same
-- transaction as this mapping, before the worker starts. One row per dispatch; a dispatch that
-- was never written back keeps its mapping, which is what crash recovery keys on.
CREATE TABLE dispatches (
    operation_id       TEXT PRIMARY KEY REFERENCES operations(id),
    parent_task_id     TEXT NOT NULL REFERENCES tasks(id),
    parent_attempt_id  TEXT NOT NULL REFERENCES attempts(id),
    child_task_id      TEXT NOT NULL REFERENCES tasks(id),
    session_id         TEXT NOT NULL,
    engine_id          TEXT NOT NULL,
    fencing_token      INTEGER NOT NULL,
    seq                INTEGER NOT NULL,
    created_at_millis  INTEGER NOT NULL,
    UNIQUE (parent_task_id, child_task_id, fencing_token)
);

CREATE INDEX idx_dispatches_child ON dispatches(child_task_id);
CREATE INDEX idx_dispatches_parent ON dispatches(parent_task_id, seq);

-- Dispatch quota per parent Attempt (RFC section 2.6): survives restart, resets on a new
-- parent Attempt, and is decremented in the child-creation transaction.
CREATE TABLE dispatch_quota (
    parent_task_id     TEXT NOT NULL REFERENCES tasks(id),
    parent_attempt_id  TEXT NOT NULL REFERENCES attempts(id),
    used               INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (parent_task_id, parent_attempt_id)
);

-- Parent parked in WaitingChildren with its persisted wait deadline (RFC section 2.4).
CREATE TABLE parent_waits (
    parent_task_id     TEXT PRIMARY KEY REFERENCES tasks(id),
    parent_attempt_id  TEXT NOT NULL REFERENCES attempts(id),
    deadline_millis    INTEGER NOT NULL,
    woken_seq          INTEGER,
    created_at_millis  INTEGER NOT NULL
);

-- Coalesced wake per (parent_task_id, parent_attempt_id): one row per batch, ever.
CREATE TABLE parent_wakes (
    parent_task_id     TEXT NOT NULL REFERENCES tasks(id),
    parent_attempt_id  TEXT NOT NULL REFERENCES attempts(id),
    woken_at_millis    INTEGER NOT NULL,
    PRIMARY KEY (parent_task_id, parent_attempt_id)
);

-- Agent inbox (RFC section 2.1). Delivery is deduplicated by (parent_task_id, key); the
-- `seq` is the orchestration_seq value of the write that produced the entry, so inbox reads
-- observe a prefix of the parent's causal order.
CREATE TABLE agent_inbox (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    parent_task_id     TEXT NOT NULL REFERENCES tasks(id),
    key                TEXT NOT NULL CHECK (length(trim(key)) > 0),
    child_task_id      TEXT NOT NULL REFERENCES tasks(id),
    kind               TEXT NOT NULL CHECK (kind IN ('completed', 'failed', 'needs_human_check', 'notice')),
    seq                INTEGER NOT NULL,
    consumed_at_millis INTEGER,
    created_at_millis  INTEGER NOT NULL,
    UNIQUE (parent_task_id, key)
);

CREATE INDEX idx_agent_inbox_unconsumed ON agent_inbox(parent_task_id, consumed_at_millis, seq);

-- Standing authorization bound to one Task/Attempt (RFC section 2.3): principal + harness id +
-- purpose + exact tool set. Bundles may only tighten, so the stored set is the narrowest grant.
CREATE TABLE standing_authorizations (
    task_id            TEXT NOT NULL REFERENCES tasks(id),
    attempt_id         TEXT NOT NULL REFERENCES attempts(id),
    principal          TEXT NOT NULL,
    harness_id         TEXT NOT NULL,
    purpose            TEXT NOT NULL CHECK (purpose IN ('implement', 'review', 'explore', 'search')),
    tool_set           TEXT NOT NULL,
    expires_at_millis  INTEGER NOT NULL,
    revoked_at_millis  INTEGER,
    PRIMARY KEY (task_id, attempt_id, principal)
);

-- Process-stop evidence for local workers (RFC section 3.3, C-18): PID + process start time +
-- process-tree snapshot. A worker counts as stopped only when its whole tree is confirmed gone.
CREATE TABLE child_processes (
    child_task_id      TEXT PRIMARY KEY REFERENCES tasks(id),
    operation_id       TEXT NOT NULL REFERENCES operations(id),
    pid                INTEGER NOT NULL,
    process_start      TEXT NOT NULL,
    tree_snapshot      TEXT NOT NULL,
    recorded_at_millis INTEGER NOT NULL
);
