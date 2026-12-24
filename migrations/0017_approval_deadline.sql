-- Phase 23-C approval wait deadline (RFC 0006 section 2.4, C-10).
--
-- `ask_timeout` is a persisted wall-clock deadline: it keeps counting across restarts and
-- downtime, and a restart never resets it. NULL means the approval waits without a timeout.
-- Existing approval rows keep NULL and no existing constraint changes.
ALTER TABLE approvals ADD COLUMN deadline_at INTEGER;
