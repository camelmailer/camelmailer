-- A held outgoing message whose hold was cancelled (POST
-- /api/v2/server/messages/{id}/cancel, as Postal's cancel_hold) ends as
-- `HoldCancelled`: it stays in the history, is never sent, and its
-- delivery entry carries the same status. Teach both status checks that
-- value; every existing value stays allowed.
ALTER TABLE messages DROP CONSTRAINT messages_status_check;
ALTER TABLE messages ADD CONSTRAINT messages_status_check
    CHECK (status IN ('Pending', 'Sent', 'SoftFail', 'HardFail', 'Held', 'Bounced', 'Processed',
                      'HoldCancelled'));
ALTER TABLE deliveries DROP CONSTRAINT deliveries_status_check;
ALTER TABLE deliveries ADD CONSTRAINT deliveries_status_check
    CHECK (status IN ('Sent', 'SoftFail', 'HardFail', 'Held', 'Bounced', 'Processed',
                      'HoldCancelled'));
