CREATE TABLE codex_turns (
    seal TEXT PRIMARY KEY REFERENCES artifacts(digest),
    run_id TEXT NOT NULL,
    generation TEXT NOT NULL,
    effect_id TEXT NOT NULL UNIQUE,
    owner TEXT NOT NULL,
    workspace TEXT NOT NULL,
    workspace_revision TEXT NOT NULL,
    backend_revision TEXT NOT NULL,
    policy_revision TEXT NOT NULL,
    account TEXT,
    instance TEXT UNIQUE,
    thread TEXT,
    turn TEXT,
    phase TEXT NOT NULL CHECK(phase IN ('new','bound','claimed','acknowledged','completed','failed','interrupted','unknown','unsent')),
    receipt_ref TEXT REFERENCES artifacts(digest)
) STRICT;
CREATE INDEX codex_threads ON codex_turns(thread,owner,workspace,backend_revision,account);
