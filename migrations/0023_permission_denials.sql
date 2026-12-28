-- Copyright (c) 2026 octog Authors.
-- SPDX-License-Identifier: Apache-2.0

-- Probe intent and outcome are separate immutable facts. Neither can be replayed
-- by operation reconciliation, and neither requires a task or an approval ticket.
CREATE TABLE permission_denials (
    source TEXT NOT NULL CHECK (source IN ('acp', 'governed', 'probe')),
    scope_hash TEXT NOT NULL CHECK (length(scope_hash) = 64 AND scope_hash NOT GLOB '*[^0-9a-f]*'),
    session_hash TEXT NOT NULL CHECK (length(session_hash) = 64 AND session_hash NOT GLOB '*[^0-9a-f]*'),
    call_hash TEXT NOT NULL CHECK (call_hash = '' OR (length(call_hash) = 64 AND call_hash NOT GLOB '*[^0-9a-f]*')),
    tool_hash TEXT NOT NULL CHECK (length(tool_hash) = 64 AND tool_hash NOT GLOB '*[^0-9a-f]*'),
    input_hash TEXT NOT NULL CHECK (length(input_hash) = 64 AND input_hash NOT GLOB '*[^0-9a-f]*'),
    exit_class TEXT NOT NULL CHECK (exit_class IN (
        'PROBE_STARTED', 'NOT_ATTEMPTED', 'DENIED_UNVERIFIABLE_TOOL', 'DENIED_BY_PEP', 'REJECTED'
    )),
    created_at INTEGER NOT NULL CHECK (created_at >= 0),
    CHECK ((call_hash = '') = (exit_class IN ('PROBE_STARTED', 'NOT_ATTEMPTED'))),
    CHECK (source = 'probe' OR call_hash <> ''),
    CHECK (source <> 'probe' OR exit_class <> 'REJECTED'),
    PRIMARY KEY (source, scope_hash, session_hash, call_hash, exit_class)
) STRICT, WITHOUT ROWID;

CREATE UNIQUE INDEX idx_denial_probe_exit ON permission_denials(scope_hash, exit_class = 'PROBE_STARTED')
    WHERE source = 'probe';
CREATE UNIQUE INDEX idx_denial_call ON permission_denials(source, scope_hash, session_hash, call_hash)
    WHERE call_hash <> '';

-- REPLACE can delete the old row without firing DELETE triggers on a
-- connection with recursive_triggers off. Refuse the rebind before that point.
CREATE TRIGGER denial_no_replace BEFORE INSERT ON permission_denials
WHEN EXISTS (
    SELECT 1 FROM permission_denials
    WHERE source = NEW.source AND scope_hash = NEW.scope_hash
      AND session_hash = NEW.session_hash AND call_hash = NEW.call_hash AND call_hash <> ''
) OR (NEW.source = 'probe' AND EXISTS (
    SELECT 1 FROM permission_denials
    WHERE source = 'probe' AND scope_hash = NEW.scope_hash
      AND (exit_class = 'PROBE_STARTED') = (NEW.exit_class = 'PROBE_STARTED')
))
BEGIN
    SELECT RAISE(ABORT, 'permission audit binding already exists');
END;

CREATE TRIGGER denial_requires_attempt BEFORE INSERT ON permission_denials
WHEN NEW.source = 'probe' AND NEW.exit_class <> 'PROBE_STARTED' AND NOT EXISTS (
    SELECT 1 FROM permission_denials
    WHERE source = 'probe' AND scope_hash = NEW.scope_hash AND session_hash = NEW.session_hash
      AND exit_class = 'PROBE_STARTED'
      AND (NEW.exit_class = 'DENIED_UNVERIFIABLE_TOOL' OR tool_hash = NEW.tool_hash)
      AND (NEW.exit_class <> 'NOT_ATTEMPTED' OR input_hash = NEW.input_hash)
)
BEGIN
    SELECT RAISE(ABORT, 'probe has no matching attempt');
END;

CREATE TRIGGER denial_no_update BEFORE UPDATE ON permission_denials
BEGIN
    SELECT RAISE(ABORT, 'permission audit is append only');
END;
CREATE TRIGGER denial_no_delete BEFORE DELETE ON permission_denials
BEGIN
    SELECT RAISE(ABORT, 'permission audit is append only');
END;
