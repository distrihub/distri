-- T5822: the durable tick reconciles open `SubAgent` calls whose child ended
-- (`list_sub_agent_calls_to_reconcile`, oldest first); this partial index
-- keeps that read on the open sub-agent calls only.
CREATE INDEX IF NOT EXISTS idx_pending_calls_open_sub_agent ON pending_calls (created_at, id)
    WHERE status = 'pending' AND kind = 'sub_agent';
