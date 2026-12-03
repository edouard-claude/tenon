CREATE TABLE command_profiles (
    name TEXT PRIMARY KEY,
    revision TEXT NOT NULL REFERENCES artifacts(digest),
    epoch TEXT NOT NULL,
    enabled INTEGER NOT NULL CHECK(enabled IN (0,1))
) STRICT;
CREATE TABLE command_proposals (
    seal TEXT PRIMARY KEY REFERENCES artifacts(digest),
    command TEXT NOT NULL REFERENCES command_profiles(name),
    epoch TEXT NOT NULL
) STRICT;
