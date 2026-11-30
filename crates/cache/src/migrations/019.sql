-- When the server last had evidence that each repository is private, in
-- UTC Unix milliseconds by its own clock. A public observation applies only
-- when it started after this, so a stale one never overwrites newer private
-- evidence. Rows stored private count as private from the migration on.
ALTER TABLE server_repositories ADD COLUMN private_at INTEGER NOT NULL DEFAULT 0;
UPDATE server_repositories SET private_at = CAST(strftime('%s', 'now') AS INTEGER) * 1000 WHERE private = 1;
PRAGMA user_version = 19;
