CREATE TABLE IF NOT EXISTS meeting_state (
    id INTEGER PRIMARY KEY CHECK (id=1),
    account TEXT NOT NULL DEFAULT '',
    secret BLOB NOT NULL DEFAULT X'',
    epoch TEXT NOT NULL DEFAULT '',
    task TEXT
);
INSERT OR IGNORE INTO meeting_state(id) VALUES(1);
