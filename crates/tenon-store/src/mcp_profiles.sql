CREATE TABLE IF NOT EXISTS mcp_approved_profiles (
    name TEXT NOT NULL,
    revision TEXT NOT NULL,
    definition TEXT NOT NULL,
    PRIMARY KEY (name, revision)
) STRICT;
