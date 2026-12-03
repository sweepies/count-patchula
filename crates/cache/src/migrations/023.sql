-- The dashboard-within-F due reason is gone: a replay that finds the
-- dashboard's content changed runs the repository at once. A row held for
-- it (reason 8) is due now, as an unsettled one (0) is; the settings
-- reason moves from 9 to 8.
UPDATE fleet_settled SET due_at = 0, due_reason = 0 WHERE due_reason = 8;
UPDATE fleet_settled SET due_reason = 8 WHERE due_reason = 9;
-- Queued work caused by that due time is unsettled work instead, which
-- runs it as the replay decides. The dashboard tick's own cause, the bare
-- "Dashboard", is another and stays.
UPDATE server_work_causes
  SET attribution = replace(attribution, '{"Due":"Dashboard"}', '{"Due":"Unsettled"}')
  WHERE instr(attribution, '{"Due":"Dashboard"}') > 0;
PRAGMA user_version = 23;
