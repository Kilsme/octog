-- Copyright (c) 2026 octog Authors.
-- SPDX-License-Identifier: Apache-2.0

-- Cover grouped counts, the failed-task tie break and the watchdog range scan.
CREATE INDEX idx_tasks_status_time ON tasks(status, updated_at, created_at, id);

-- The current running task follows creation order, independently of update time.
CREATE INDEX idx_tasks_running_creation ON tasks(status, created_at, id) WHERE status = 'running';
