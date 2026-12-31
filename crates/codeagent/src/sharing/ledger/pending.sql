CREATE TABLE IF NOT EXISTS pending (
    remote INTEGER NOT NULL, attempt BLOB NOT NULL, node BLOB NOT NULL,
    input INTEGER NOT NULL, output INTEGER NOT NULL, total INTEGER NOT NULL,
    PRIMARY KEY(remote, attempt)
);
