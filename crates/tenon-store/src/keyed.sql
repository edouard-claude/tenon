CREATE TABLE keyed_claims (
    seal TEXT PRIMARY KEY REFERENCES artifacts(digest),
    source TEXT NOT NULL UNIQUE,
    actor TEXT NOT NULL,
    workspace TEXT NOT NULL REFERENCES workspaces(id),
    revision TEXT NOT NULL,
    session TEXT NOT NULL REFERENCES managed_sessions(id),
    request TEXT NOT NULL REFERENCES artifacts(digest),
    config TEXT NOT NULL,
    key TEXT NOT NULL,
    UNIQUE(actor,key)
) STRICT;
CREATE TABLE keyed_acceptances (
    seal TEXT PRIMARY KEY REFERENCES keyed_claims(seal),
    target TEXT NOT NULL UNIQUE REFERENCES run_requests(run_id),
    receipt TEXT NOT NULL REFERENCES artifacts(digest),
    reply TEXT NOT NULL REFERENCES artifacts(digest)
) STRICT;
CREATE TABLE keyed_disputes (
    seal TEXT PRIMARY KEY REFERENCES keyed_claims(seal),
    observed TEXT NOT NULL REFERENCES artifacts(digest),
    at TEXT NOT NULL
) STRICT;
