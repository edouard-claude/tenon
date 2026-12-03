CREATE TABLE IF NOT EXISTS schedule_revisions (
    id TEXT NOT NULL,
    revision TEXT NOT NULL,
    workflow_id TEXT NOT NULL,
    workflow_revision TEXT NOT NULL,
    definition TEXT NOT NULL,
    PRIMARY KEY (id, revision),
    FOREIGN KEY (workflow_id, workflow_revision) REFERENCES workflow_revisions(id, revision)
) STRICT;
CREATE TABLE IF NOT EXISTS schedules (
    id TEXT PRIMARY KEY,
    revision TEXT NOT NULL,
    principal TEXT NOT NULL,
    cursor_utc TEXT NOT NULL,
    last_run_id TEXT,
    FOREIGN KEY (id, revision) REFERENCES schedule_revisions(id,revision)
) STRICT;
CREATE TABLE IF NOT EXISTS fires (
    schedule_id TEXT NOT NULL,
    scheduled_utc TEXT NOT NULL,
    schedule_revision TEXT NOT NULL,
    status TEXT NOT NULL CHECK(status IN ('admitted','misfire','overlap','denied')),
    run_id TEXT UNIQUE,
    workspace_revision TEXT,
    policy_revision TEXT,
    CHECK ((status='admitted')=(run_id IS NOT NULL)
       AND (run_id IS NULL)=(workspace_revision IS NULL)
       AND (run_id IS NULL)=(policy_revision IS NULL)),
    PRIMARY KEY(schedule_id,scheduled_utc),
    FOREIGN KEY(schedule_id,schedule_revision) REFERENCES schedule_revisions(id,revision)
) STRICT;
