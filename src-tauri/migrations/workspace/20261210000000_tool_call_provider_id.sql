-- The id the provider gave a tool call. Providers may reuse one for several
-- calls, so `id` is CLAI's own. NULL where provider requests carry `id`
-- itself: calls recorded before this column, and calls whose CLI does not
-- report the model's id.
ALTER TABLE assistant_tool_calls ADD COLUMN provider_call_id TEXT;
