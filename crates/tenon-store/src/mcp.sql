CREATE TABLE IF NOT EXISTS mcp_connections (
    name TEXT PRIMARY KEY,
    definition TEXT NOT NULL,
    revision TEXT NOT NULL,
    epoch TEXT NOT NULL,
    enabled INTEGER NOT NULL CHECK (enabled IN (0,1)),
    catalog_ref TEXT REFERENCES artifacts(digest)
) STRICT;
