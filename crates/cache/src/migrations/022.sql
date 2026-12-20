-- When the server last heard that the row's package was published, in UTC
-- Unix milliseconds by its own clock: a registry's publish event names the
-- package, and the catalog rows of that name are not served from the store,
-- and are read live by the runs that list them, until one is observed after
-- the event. The index finds the rows an event names.
ALTER TABLE fleet_watch ADD COLUMN published_at INTEGER;
CREATE INDEX fleet_watch_name ON fleet_watch(name, kind);
PRAGMA user_version = 22;
