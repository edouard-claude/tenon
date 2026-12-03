CREATE TABLE IF NOT EXISTS session_forks (
    session_id TEXT PRIMARY KEY,
    source_session TEXT NOT NULL,
    source_run TEXT NOT NULL,
    source_seq TEXT NOT NULL,
    checkpoint TEXT,
    agent TEXT NOT NULL,
    snapshot TEXT NOT NULL REFERENCES artifacts(digest),
    CHECK (session_id != source_session)
) STRICT;
