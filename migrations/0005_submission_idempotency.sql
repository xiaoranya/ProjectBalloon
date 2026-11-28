-- Submission idempotency keys (P2-19 of docs/dev/code-audit-2026-11-25.md).
--
-- A client that times out while submitting and retries used to create a second
-- submission and a second penalty. The optional `Idempotency-Key` header now
-- lands in this column; the partial unique index makes a concurrent replay of
-- the same key impossible while leaving every keyless (legacy client) path
-- untouched.

ALTER TABLE submissions ADD COLUMN client_request_key varchar(128) NULL;

CREATE UNIQUE INDEX submissions_team_client_request_key_key
    ON submissions (team_id, client_request_key)
    WHERE client_request_key IS NOT NULL;
