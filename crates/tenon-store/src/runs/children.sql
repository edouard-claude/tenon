CREATE TABLE workflow_children(
    parent TEXT NOT NULL,
    generation TEXT NOT NULL,
    node TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    child TEXT NOT NULL UNIQUE REFERENCES run_requests(run_id),
    deadline TEXT NOT NULL,
    tokens INTEGER NOT NULL CHECK(tokens>0),
    PRIMARY KEY(parent,node,ordinal)
) STRICT;
