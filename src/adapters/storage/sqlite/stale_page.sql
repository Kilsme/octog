-- Copyright (c) 2026 octog Authors.
-- SPDX-License-Identifier: Apache-2.0

-- Committed timeouts leave the running range. Advance past the last observed
-- key even when every timeout was blocked so later rows cannot starve.
-- Blocked rows stay Running and are eligible again next sweep.
SELECT id, status, created_at, updated_at FROM tasks
WHERE status = 'running' AND (updated_at, created_at, id) > (?1, ?2, ?3)
  AND updated_at <= ?4
ORDER BY updated_at, created_at, id LIMIT ?5;
