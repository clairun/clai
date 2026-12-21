CREATE TABLE assistant_usage (
 attempt_id TEXT NOT NULL, unit_id TEXT NOT NULL,
 session_id TEXT NOT NULL REFERENCES assistant_sessions(id) ON DELETE CASCADE,
 task_id TEXT, run_id TEXT,
 received_ms INTEGER NOT NULL CHECK(received_ms>=0),
 purpose TEXT NOT NULL CHECK(purpose IN ('chat','auto','manual')),
 transport TEXT NOT NULL CHECK(transport IN ('api','cli')),
 connection_id TEXT NOT NULL, protocol_id TEXT NOT NULL,
 requested_model TEXT, reported_model TEXT,
 origin TEXT NOT NULL CHECK(origin IN ('reported','requested','mixed','unknown')),
 scope TEXT NOT NULL CHECK(scope IN ('request','aggregate','step')),
 outcome TEXT NOT NULL CHECK(outcome IN ('ok','error','cancelled')),
 gap TEXT CHECK(gap IN ('unsupported','absent','interrupted','ambiguous','invalid','partial')),
 partial_input INTEGER CHECK(partial_input>=0), partial_output INTEGER CHECK(partial_output>=0),
 input INTEGER, output INTEGER, cache_read INTEGER, cache_write INTEGER, reasoning INTEGER,
 CHECK((gap IS 'partial' AND ((partial_input IS NULL)<>(partial_output IS NULL))) OR
       (gap IS NOT 'partial' AND partial_input IS NULL AND partial_output IS NULL)),
 PRIMARY KEY(attempt_id,unit_id),
 CHECK((origin='reported' AND reported_model IS NOT NULL) OR
       (origin<>'reported' AND reported_model IS NULL)),
 CHECK(origin<>'requested' OR requested_model IS NOT NULL),
 CHECK((gap IS NULL AND input IS NOT NULL AND output IS NOT NULL) OR
       (gap IS NOT NULL AND input IS NULL AND output IS NULL AND
        cache_read IS NULL AND cache_write IS NULL AND reasoning IS NULL)),
 CHECK(input>=0 AND output>=0 AND input<=9223372036854775807-output),
 CHECK(cache_read>=0 AND cache_write>=0 AND reasoning>=0),
 CHECK(coalesce(cache_read,0)<=input-coalesce(cache_write,0) AND reasoning<=output)
) STRICT;
CREATE INDEX usage_time ON assistant_usage(received_ms);
CREATE INDEX usage_task_time ON assistant_usage(task_id,received_ms);
CREATE INDEX usage_session ON assistant_usage(session_id);
