CREATE TABLE contract_heads (
    id TEXT PRIMARY KEY,
    revision TEXT NOT NULL REFERENCES artifacts(digest)
) STRICT;
CREATE TABLE workflow_sessions (
    run_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES managed_sessions(id)
) STRICT;
