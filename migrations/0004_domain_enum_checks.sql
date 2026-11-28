-- Domain enum CHECK constraints (P2-90 of docs/dev/code-audit-2026-11-25.md).
--
-- `contests.status`, `submissions.status` and `submissions.verdict` already
-- gained CHECK constraints at the end of 0001. The remaining free-text enum
-- columns get the same treatment here. Every constraint is `NOT VALID`: it
-- binds new writes immediately, while historical rows that predate the Rust
-- side validation (for example the legacy `pypy3` entry in the old
-- `contest_problems.languages` default) keep the database startable. A later
-- migration can `VALIDATE CONSTRAINT` once a data survey confirms the
-- historical rows are clean.

ALTER TABLE users
    ADD CONSTRAINT users_user_type_known
        CHECK (user_type IN ('SUPER_ADMIN', 'STAFF', 'TEAM', 'INDIVIDUAL'))
        NOT VALID;

ALTER TABLE submissions
    ADD CONSTRAINT submissions_language_known
        CHECK (language IN ('c', 'cpp', 'java', 'go', 'rust', 'output', 'python'))
        NOT VALID;

ALTER TABLE judgements
    ADD CONSTRAINT judgements_verdict_known
        CHECK (verdict IN (
            'ACCEPTED', 'WRONG_ANSWER', 'COMPILE_ERROR', 'RUNTIME_ERROR',
            'TIME_LIMIT_EXCEEDED', 'MEMORY_LIMIT_EXCEEDED',
            'OUTPUT_LIMIT_EXCEEDED', 'SYSTEM_ERROR', 'CANCELLED'
        ))
        NOT VALID;

ALTER TABLE runs
    ADD CONSTRAINT runs_verdict_known
        CHECK (verdict IN (
            'ACCEPTED', 'WRONG_ANSWER', 'COMPILE_ERROR', 'RUNTIME_ERROR',
            'TIME_LIMIT_EXCEEDED', 'MEMORY_LIMIT_EXCEEDED',
            'OUTPUT_LIMIT_EXCEEDED', 'SYSTEM_ERROR', 'CANCELLED'
        ))
        NOT VALID;

-- The scope-shape constraint never required a PRACTICE submission to leave
-- `team_id` empty, so a practice row could carry a stale team reference. Drop
-- and re-add it with the missing predicate (NOT VALID for the same reason as
-- above).
ALTER TABLE submissions DROP CONSTRAINT submissions_scope_shape;

ALTER TABLE submissions
    ADD CONSTRAINT submissions_scope_shape CHECK (
        (submission_scope = 'CONTEST' AND contest_id IS NOT NULL AND team_id IS NOT NULL)
        OR (submission_scope = 'PRACTICE' AND contest_id IS NULL
            AND participant_user_id IS NOT NULL AND team_id IS NULL)
    ) NOT VALID;
