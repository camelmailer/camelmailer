-- A queue row a person put there on purpose: a held outgoing message that
-- was released from the dashboard or the API. The worker skips the checks
-- that hold mail (the suppression list) for such a row, so a released
-- message is sent instead of being held again. Rows the pipeline queues
-- itself keep the default.
ALTER TABLE queued_messages ADD COLUMN manual BOOLEAN NOT NULL DEFAULT FALSE;
