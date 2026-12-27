-- Copyright (c) 2026 octog Authors.
-- SPDX-License-Identifier: Apache-2.0

-- Validate every row, including those not selected as representatives. As in
-- task_record, require nonempty printable ASCII. SQLite TEXT alone does not guarantee UTF-8.
-- Legacy child IDs may exceed the response limit. TaskManager owns
-- request syntax, including the first character and reserved separators.
-- Storage permits epoch zero for legacy rows (0005) and internal transitions.
-- HTTP requests independently require positive timestamps.
-- Group by the exact persisted status. Rust uses TaskStatus::parse on each
-- representative, so unknown or differently cased values fail without folding.
-- With N known statuses, any N+1 distinct groups include an unknown status.
-- The bound detects corruption independently of SQLite's group order.
WITH totals AS (
    SELECT status, COUNT(*) AS n, MAX(updated_at) AS latest,
           MIN(typeof(id) = 'text' AND id <> ''
               AND id NOT GLOB '*[^ -~]*' AND instr(id, char(0)) = 0
               AND typeof(created_at) = 'integer' AND created_at >= 0
               AND typeof(updated_at) = 'integer' AND updated_at >= 0) AS valid
    FROM tasks GROUP BY status LIMIT ?1
)
-- Return the first task in list order tied for the latest update in each
-- group. The current running task is the last in list order, independently
-- of which statuses the monitor treats as errors. All reads share a snapshot.
-- A 256th ASCII byte distinguishes legacy IDs from every reportable ID,
-- even when two status groups tie. Rust omits these IDs instead of exposing
-- a truncated identity. The subqueries still order by the full stored key.
SELECT substr(candidate.id, 1, 256), candidate.status, candidate.created_at, candidate.updated_at,
       totals.n, totals.valid,
       CASE WHEN totals.status = 'running' THEN
           (SELECT substr(id, 1, 256) FROM tasks WHERE status = 'running'
            ORDER BY created_at DESC, id DESC LIMIT 1)
       END
FROM totals
JOIN tasks AS candidate ON candidate.rowid = (
    SELECT rowid FROM tasks WHERE status = totals.status AND updated_at = totals.latest
    ORDER BY created_at, id LIMIT 1
);
