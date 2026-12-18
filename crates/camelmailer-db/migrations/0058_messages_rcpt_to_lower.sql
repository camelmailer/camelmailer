-- A stored lower-case copy of the recipient address, indexed per server.
--
-- The recipient list and the exact `rcpt_to` filter group and compare
-- addresses case-insensitively. An expression index on `lower(rcpt_to)`
-- never qualifies under the FORCE row-level security policy on messages:
-- `lower()` is not leakproof, so the planner has to evaluate it after the
-- policy's server_id check and falls back to scanning the server's rows.
-- Comparing a plain column with `=` (texteq, which is leakproof) lets the
-- index below be used.
--
-- The column is GENERATED ALWAYS ... STORED, so every write path (API,
-- SMTP, import, inbound) fills it without code changes, and the value can
-- never drift from rcpt_to. Adding it rewrites the messages table once and
-- holds an ACCESS EXCLUSIVE lock for the duration (a DDL rewrite, so it is
-- not subject to row-level security and fills every tenant's rows). On a
-- test database with one million messages (1.5 GB including indexes) the
-- whole migration took about 60 seconds; see docs/high-availability.md,
-- "Upgrade notes".

ALTER TABLE messages
    ADD COLUMN rcpt_to_lower TEXT GENERATED ALWAYS AS (lower(rcpt_to)) STORED;

-- Exact address lookups (/recipients/{address}, /messages?rcpt_to=) and the
-- opens and clicks of one page of the recipient list, bounded by the window.
CREATE INDEX idx_messages_server_rcpt_lower
    ON messages (server_id, rcpt_to_lower, created_at);
