-- A request reserves an order before provider I/O; later messages receive
-- larger values even when their wall-clock timestamps tie or move backwards.
ALTER TABLE assistant_messages ADD COLUMN order_key INTEGER NOT NULL DEFAULT 0;
ALTER TABLE assistant_sessions ADD COLUMN next_message_order INTEGER NOT NULL DEFAULT 1;

WITH ranked AS (
    SELECT id, ROW_NUMBER() OVER (
        PARTITION BY session_id ORDER BY created_at, rowid
    ) AS position
    FROM assistant_messages
)
UPDATE assistant_messages
SET order_key = (SELECT position FROM ranked WHERE ranked.id = assistant_messages.id);

UPDATE assistant_sessions
SET next_message_order = COALESCE((
    SELECT MAX(order_key) + 1 FROM assistant_messages
    WHERE session_id = assistant_sessions.id
), 1);

CREATE UNIQUE INDEX idx_assistant_messages_session_order
    ON assistant_messages(session_id, order_key) WHERE order_key > 0;
