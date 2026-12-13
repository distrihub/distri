-- Task fields (sqlite): a task's title, kind, agent, labels, who started it,
-- how, a short number and its outputs. Tags are a JSON array of "key:value" strings.
-- Postgres twin: distri-cloud pg_migrations/20261212100000_task_fields.

ALTER TABLE tasks ADD COLUMN title TEXT;
ALTER TABLE tasks ADD COLUMN kind TEXT;
ALTER TABLE tasks ADD COLUMN agent_id TEXT;
ALTER TABLE tasks ADD COLUMN tags TEXT NOT NULL DEFAULT '[]';
ALTER TABLE tasks ADD COLUMN started_by TEXT;
ALTER TABLE tasks ADD COLUMN via TEXT;
ALTER TABLE tasks ADD COLUMN n BIGINT;
-- What the task made elsewhere: a JSON array of {kind, id, title, url}.
ALTER TABLE tasks ADD COLUMN outputs TEXT NOT NULL DEFAULT '[]';

-- The agent of tasks made before: the invocation's first target.
UPDATE tasks
   SET agent_id = CASE json_extract(invocation, '$.targets[0].agent.type')
                      WHEN 'named' THEN json_extract(invocation, '$.targets[0].agent.agent_id')
                      WHEN 'ad_hoc' THEN '_adhoc_base'
                  END
 WHERE agent_id IS NULL AND json_valid(invocation);

CREATE INDEX IF NOT EXISTS idx_tasks_kind ON tasks(kind) WHERE kind IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_tasks_agent_id ON tasks(agent_id) WHERE agent_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_tasks_updated_at ON tasks(updated_at);
