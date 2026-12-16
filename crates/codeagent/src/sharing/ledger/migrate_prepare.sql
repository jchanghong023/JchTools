ALTER TABLE metadata DROP COLUMN secret;
ALTER TABLE attempts RENAME TO legacy_attempts;
DROP INDEX missing_by_day;
DROP INDEX open_attempts;
ALTER TABLE node_day RENAME TO historical_node_day;
CREATE TEMP TABLE migrated_employees (id BLOB PRIMARY KEY, employee TEXT NOT NULL) STRICT;
