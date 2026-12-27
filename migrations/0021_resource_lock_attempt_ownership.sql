-- Issue #70: legacy rows have no verifiable Attempt owner. Locks are ephemeral, so upgrade
-- discards them rather than guessing an owner; recovery and normal scheduling reacquire them.
CREATE TABLE resource_locks_attempted (
    key TEXT PRIMARY KEY,
    owner_task_id TEXT NOT NULL,
    owner_attempt_id TEXT NOT NULL,
    expires_at INTEGER NOT NULL
);

DROP TABLE resource_locks;
ALTER TABLE resource_locks_attempted RENAME TO resource_locks;

CREATE INDEX idx_resource_locks_owner
    ON resource_locks(owner_task_id, owner_attempt_id);
CREATE INDEX idx_resource_locks_expiry ON resource_locks(expires_at);
