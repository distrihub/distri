-- T6086: the durable tick wakes parked tasks that nothing will wake
-- (`RunQueue::wake_stranded`); this partial index keeps that read on parked
-- rows only.
CREATE INDEX IF NOT EXISTS idx_tasks_parked ON tasks (id)
    WHERE waiting_on IS NOT NULL AND ready_at IS NULL AND lease_id IS NULL;
