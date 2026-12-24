CREATE TABLE IF NOT EXISTS allowed_accounts (
    account TEXT PRIMARY KEY COLLATE NOCASE
) STRICT;
CREATE TABLE IF NOT EXISTS allowed_account_names (
    account TEXT PRIMARY KEY COLLATE NOCASE,
    name TEXT NOT NULL
) STRICT;
CREATE TRIGGER IF NOT EXISTS remove_allowed_account_name
AFTER DELETE ON allowed_accounts BEGIN
    DELETE FROM allowed_account_names WHERE account = old.account;
END;
