-- Tasks another workspace asked for: that workspace, where its answer goes
-- there (a task id, or `workspace` for its main conversation), and the last
-- cycle whose result needs no further delivery. NULL for this workspace's own
-- tasks, whose result is written in the transaction that ends the cycle.
ALTER TABLE workspace_tasks ADD COLUMN asked_by_workspace_id TEXT;
ALTER TABLE workspace_tasks ADD COLUMN reply_address TEXT;
ALTER TABLE workspace_tasks ADD COLUMN delivered_cycle INTEGER;
