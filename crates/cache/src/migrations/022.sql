-- Typed causes and the settled table. Every queued cause becomes
-- `Recovered`, which runs in full; check candidates move into the causes,
-- so the queue row's column goes.
UPDATE server_work_causes SET attribution = json_object(
  'causes', json('["Recovered"]'),
  'deliveries', json(COALESCE(json_extract(attribution, '$.deliveries'), '[]')));
ALTER TABLE server_work DROP COLUMN check_prs;
-- One row per listed repository: what its last settle left, when it is
-- next due and when the catch-up probe next reads it. Triggers keep it in
-- step with `server_repositories`, so a listed repository always has one.
-- A row nothing has settled yet has `configured` NULL and is due at once.
CREATE TABLE fleet_settled (
  installation INTEGER NOT NULL,
  repo TEXT NOT NULL,
  version INTEGER NOT NULL DEFAULT 0,
  scope TEXT,
  fingerprint TEXT,
  configured INTEGER,
  head TEXT,
  branch TEXT,
  evaluated TEXT,
  evaluated_at INTEGER,
  written TEXT,
  ran_at INTEGER,
  demand TEXT,
  dashboard TEXT,
  observation TEXT,
  reads_checks INTEGER NOT NULL DEFAULT 0,
  due_at INTEGER,
  due_reason INTEGER,
  per_hour_due INTEGER,
  probe_at INTEGER NOT NULL DEFAULT 0,
  verified_at INTEGER,
  probe_failures INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (installation, repo)
) WITHOUT ROWID;
CREATE INDEX fleet_settled_due ON fleet_settled(due_at);
CREATE INDEX fleet_settled_probe ON fleet_settled(installation, probe_at);
INSERT INTO fleet_settled(installation, repo, due_at, due_reason)
  SELECT installation, repo, 0, 0 FROM server_repositories;
CREATE TRIGGER fleet_settled_listed AFTER INSERT ON server_repositories BEGIN
  INSERT OR IGNORE INTO fleet_settled(installation, repo, due_at, due_reason)
    VALUES (new.installation, new.repo, 0, 0);
END;
CREATE TRIGGER fleet_settled_moved AFTER UPDATE OF installation ON server_repositories
  WHEN old.installation <> new.installation BEGIN
  DELETE FROM fleet_settled WHERE installation = old.installation AND repo = old.repo;
  INSERT OR IGNORE INTO fleet_settled(installation, repo, due_at, due_reason)
    VALUES (new.installation, new.repo, 0, 0);
END;
CREATE TRIGGER fleet_settled_removed AFTER DELETE ON server_repositories BEGIN
  DELETE FROM fleet_settled WHERE installation = old.installation AND repo = old.repo;
END;
PRAGMA user_version = 22;
