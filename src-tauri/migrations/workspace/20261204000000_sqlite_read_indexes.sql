-- Message pages, history and recent conversation reads include zero order keys.
CREATE INDEX idx_assistant_messages_session_order_read ON assistant_messages(session_id, order_key);

-- Task-by-session lookups and task exclusion in the manager session lookup.
CREATE INDEX idx_workspace_tasks_session ON workspace_tasks(session_id);

-- Find the newest session for the workspace manager's automation id.
CREATE INDEX idx_assistant_sessions_automation
    ON assistant_sessions(json_extract(context_json, '$.automationId'), updated_at DESC, id DESC);

-- List the most recently updated workspace tasks without sorting every task.
CREATE INDEX idx_workspace_tasks_updated ON workspace_tasks(updated_at DESC, created_at DESC);
