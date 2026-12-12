-- P3-059: the judge contract reports capacity/active_tasks as u16 (max
-- 65535), while the columns were smallint (max 32767) — an over-reporting
-- worker would fail the heartbeat write with a 500. Widen to integer to
-- match the wire contract. The table is tiny (one row per judge worker), so
-- the ALTER is instantaneous.
ALTER TABLE judge_workers ALTER COLUMN capacity TYPE integer;
ALTER TABLE judge_workers ALTER COLUMN active_tasks TYPE integer;
