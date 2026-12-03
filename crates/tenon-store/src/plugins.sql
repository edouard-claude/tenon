CREATE TABLE plugin_versions(
    id TEXT NOT NULL, version TEXT NOT NULL, revision TEXT NOT NULL REFERENCES artifacts(digest),
    component_digest TEXT NOT NULL REFERENCES artifacts(digest), PRIMARY KEY(id,revision)
) STRICT;
CREATE TABLE plugins(
    id TEXT PRIMARY KEY, staged TEXT NOT NULL, active TEXT,
    FOREIGN KEY(id,staged) REFERENCES plugin_versions(id,revision),
    FOREIGN KEY(id,active) REFERENCES plugin_versions(id,revision)
) STRICT;
CREATE TABLE plugin_audit(
    seq INTEGER PRIMARY KEY, id TEXT NOT NULL, revision TEXT NOT NULL,
    action TEXT NOT NULL, at TEXT NOT NULL,
    FOREIGN KEY(id,revision) REFERENCES plugin_versions(id,revision)
) STRICT;
