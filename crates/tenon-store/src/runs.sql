CREATE TABLE IF NOT EXISTS managed_sessions (
    id TEXT PRIMARY KEY,
    workspace TEXT NOT NULL REFERENCES workspaces(id),
    title TEXT
) STRICT;
CREATE TABLE IF NOT EXISTS run_requests (
    run_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES managed_sessions(id),
    agent TEXT NOT NULL,
    input_ref TEXT NOT NULL REFERENCES artifacts(digest),
    workspace_revision TEXT NOT NULL,
    config_revision TEXT NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS run_requests_session ON run_requests(session_id,run_id);
CREATE INDEX IF NOT EXISTS run_queue_state ON views(json_extract(value,'$.state')) WHERE collection='run' AND key=run_id;
