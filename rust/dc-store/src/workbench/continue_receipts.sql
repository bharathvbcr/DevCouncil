-- Schema 18: durable continuation receipts for managed runs, keyed by
-- (run_id, request_id). Allows idempotent work.runs.managed.continue
-- retries to return the exact prior outcome (delivered or error) after
-- job eviction or daemon restart. Older hosts do not know this table
-- and must refuse this profile.

CREATE TABLE IF NOT EXISTS work_run_continue_receipts (
    run_id TEXT NOT NULL REFERENCES work_runs(id),
    request_id TEXT NOT NULL,
    digest TEXT NOT NULL,
    turn INTEGER NOT NULL CHECK(turn > 0),
    max_turns INTEGER NOT NULL CHECK(max_turns > 0),
    state TEXT NOT NULL CHECK(state IN ('delivered', 'unresolved', 'error')),
    error_code TEXT,
    error_message TEXT,
    recorded_at INTEGER NOT NULL,
    PRIMARY KEY (run_id, request_id)
);
CREATE INDEX IF NOT EXISTS work_run_continue_receipts_run
    ON work_run_continue_receipts(run_id, recorded_at);

UPDATE work_meta SET version = 18 WHERE id = 1;
