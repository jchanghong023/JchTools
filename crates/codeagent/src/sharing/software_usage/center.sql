CREATE TABLE IF NOT EXISTS software_usage_days (
    account TEXT NOT NULL,
    product TEXT NOT NULL,
    day TEXT NOT NULL,
    version TEXT NOT NULL,
    received_at INTEGER NOT NULL,
    PRIMARY KEY (account, product, day)
) STRICT;
