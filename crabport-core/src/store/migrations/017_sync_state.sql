-- S3 configuration sync local state & encrypted secrets.
-- Neither table is ever exported into remote sync snapshots.

CREATE TABLE IF NOT EXISTS sync_secrets (
    key   TEXT PRIMARY KEY,
    value BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS sync_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
