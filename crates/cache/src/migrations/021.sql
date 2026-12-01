-- What the poller needs on the watch rows. `observed_at` is when upstream
-- last confirmed `content`; `max_age_ms` is the shortest bound among the
-- row's dependents, each input row carrying its own; `poll_at` is when the
-- poller next re-reads the row, `NEVER` (i64::MAX) for a row nothing polls;
-- `failures` counts failed polls in a row. The tables are rebuilt rather
-- than altered: they only held what runs settled, which the next complete
-- run settles again.
DROP TABLE IF EXISTS fleet_inputs;
DROP TABLE IF EXISTS fleet_watch;
CREATE TABLE fleet_watch (
  id INTEGER PRIMARY KEY,
  kind INTEGER NOT NULL,
  scope TEXT NOT NULL,
  key TEXT NOT NULL,
  source TEXT NOT NULL,
  name TEXT NOT NULL,
  content TEXT,
  changed_at INTEGER NOT NULL,
  observed_at INTEGER,
  max_age_ms INTEGER NOT NULL,
  poll_at INTEGER NOT NULL,
  failures INTEGER NOT NULL DEFAULT 0,
  orphaned_at INTEGER,
  UNIQUE (kind, scope, key)
);
CREATE INDEX fleet_watch_orphaned ON fleet_watch(orphaned_at);
CREATE INDEX fleet_watch_poll ON fleet_watch(poll_at);
CREATE TABLE fleet_inputs (
  installation INTEGER NOT NULL,
  repo TEXT NOT NULL,
  watch INTEGER NOT NULL,
  read TEXT,
  max_age_ms INTEGER NOT NULL,
  PRIMARY KEY (installation, repo, watch)
) WITHOUT ROWID;
CREATE INDEX fleet_inputs_watch ON fleet_inputs(watch);
PRAGMA user_version = 21;
