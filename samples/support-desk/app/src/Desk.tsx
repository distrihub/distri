import { useMemo, useState } from 'react';
import { useQuestions, useTasks } from '@distri/react';
import type { TaskRow } from '@distri/core';
import { tickets } from './shop';
import { deskTools } from './tools';
import { ServeBackgroundTools } from './serveTools';
import { TicketView } from './TicketView';

const WORKFLOW = 'support_triage';

/** The ticket number a task works, from its `ticket:<id>` tag (set by the workflow's entry point). */
export function ticketOf(task: TaskRow): number | null {
  const tag = task.tags.find((t) => t.startsWith('ticket:'));
  return tag ? Number(tag.slice('ticket:'.length)) : null;
}

export function Desk({ onSignOut }: { onSignOut: () => void }) {
  const [openId, setOpenId] = useState<number>(tickets[0].id);
  const [lookupsOn, setLookupsOn] = useState(true);
  // Every support_triage task this person may see, live; and what waits on them.
  const { tasks } = useTasks({ agentId: WORKFLOW, startedOnly: false });
  const { questions } = useQuestions();
  const byTicket = useMemo(() => {
    const m = new Map<number, TaskRow>();
    for (const t of tasks) {
      const id = ticketOf(t);
      if (id !== null && !m.has(id)) m.set(id, t);
    }
    return m;
  }, [tasks]);
  const waitingOnMe = new Set(questions.map((q) => q.taskId));
  const needsMe = tickets.filter((t) => {
    const task = byTicket.get(t.id);
    return task && waitingOnMe.has(task.id);
  }).length;
  const open = tickets.find((t) => t.id === openId) ?? tickets[0];

  return (
    <div className="desk">
      <aside>
        <div className="brand">Northwind Help</div>
        <nav>
          <span className="on">Inbox {tickets.length}</span>
          <span>Customers</span>
          <span>Orders</span>
        </nav>
        <h2>Open tickets</h2>
        <ul className="tickets">
          {tickets.map((t) => {
            const task = byTicket.get(t.id);
            const line = !task
              ? 'for a person'
              : waitingOnMe.has(task.id)
                ? 'distri waits on you'
                : task.needsInput
                  ? 'distri waits on Support'
                  : task.state === 'done'
                    ? 'distri finished'
                    : task.state === 'failed'
                      ? 'distri stopped'
                      : 'distri is on it';
            return (
              <li key={t.id} className={t.id === open.id ? 'open' : ''} onClick={() => setOpenId(t.id)}>
                <div>
                  #{t.id} {t.subject}
                </div>
                <div className={`dim small ${task && waitingOnMe.has(task.id) ? 'ask' : ''}`}>
                  {t.requester.name} · {line}
                </div>
              </li>
            );
          })}
        </ul>
        <footer>
          <ServeBackgroundTools tools={deskTools} enabled={lookupsOn} />
          <label className="small">
            <input type="checkbox" checked={lookupsOn} onChange={(e) => setLookupsOn(e.target.checked)} /> let distri look up here
          </label>
          <button className="link small" onClick={onSignOut}>
            sign out
          </button>
        </footer>
      </aside>
      <main>
        <div className="crumbs">
          Tickets / #{open.id}
          {needsMe > 0 ? <span className="ask"> · distri needs you on {needsMe} ticket{needsMe > 1 ? 's' : ''}</span> : null}
        </div>
        <TicketView ticket={open} task={byTicket.get(open.id) ?? null} />
      </main>
    </div>
  );
}
