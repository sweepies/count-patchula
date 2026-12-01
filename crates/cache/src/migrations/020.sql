-- What each settled repository's answer was computed from. `fleet_watch`
-- holds one row per watched thing (a catalog, an OSV query, a git ref, a
-- mutable tag or an image tag), shared by every repository that read it;
-- `fleet_inputs` lists, per repository, the rows its last complete run read
-- and the content hash it read from each. `scope` is '' for a row read with
-- no credential, else the owning installation and its credential scope.
-- `orphaned_at` is when the maintenance pass first found the row with no
-- dependents; a settle that lists it again clears it.
CREATE TABLE fleet_watch (
  id INTEGER PRIMARY KEY,
  kind INTEGER NOT NULL,
  scope TEXT NOT NULL,
  key TEXT NOT NULL,
  source TEXT NOT NULL,
  name TEXT NOT NULL,
  content TEXT,
  changed_at INTEGER NOT NULL,
  orphaned_at INTEGER,
  UNIQUE (kind, scope, key)
);
CREATE INDEX fleet_watch_orphaned ON fleet_watch(orphaned_at) WHERE orphaned_at IS NOT NULL;
CREATE TABLE fleet_inputs (
  installation INTEGER NOT NULL,
  repo TEXT NOT NULL,
  watch INTEGER NOT NULL,
  read TEXT,
  PRIMARY KEY (installation, repo, watch)
) WITHOUT ROWID;
CREATE INDEX fleet_inputs_watch ON fleet_inputs(watch);
PRAGMA user_version = 20;
