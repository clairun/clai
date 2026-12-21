-- Automatic compaction is paused for a while after a failed attempt, per
-- session and route, so a failing summarizer is not retried on every turn
-- or across restarts. Only the scope and the expiry are stored.
CREATE TABLE assistant_compaction_pauses (
    session_id    TEXT NOT NULL REFERENCES assistant_sessions(id) ON DELETE CASCADE,
    connection_id TEXT NOT NULL,
    model_id      TEXT NOT NULL,
    paused_until  INTEGER NOT NULL,
    PRIMARY KEY (session_id, connection_id, model_id)
) WITHOUT ROWID;
