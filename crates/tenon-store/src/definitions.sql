CREATE TABLE IF NOT EXISTS workflow_revisions (
    id TEXT NOT NULL,
    revision TEXT NOT NULL,
    definition TEXT NOT NULL,
    PRIMARY KEY (id, revision)
) STRICT;
CREATE TABLE IF NOT EXISTS workflow_heads (
    id TEXT PRIMARY KEY,
    revision TEXT NOT NULL,
    FOREIGN KEY (id, revision) REFERENCES workflow_revisions(id, revision)
) STRICT;
CREATE TABLE IF NOT EXISTS workflow_layouts (
    id TEXT PRIMARY KEY REFERENCES workflow_heads(id),
    revision TEXT NOT NULL,
    definition TEXT NOT NULL
) STRICT;
