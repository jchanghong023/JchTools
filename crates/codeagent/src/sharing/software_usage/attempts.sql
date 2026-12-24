CREATE TABLE IF NOT EXISTS software_usage_attempts (
    account TEXT NOT NULL COLLATE NOCASE,
    day TEXT NOT NULL,
    PRIMARY KEY (account, day)
) STRICT;
