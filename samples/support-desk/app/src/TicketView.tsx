import { AskCard, useQuestions } from '@distri/react';
import type { TaskRow } from '@distri/core';
import type { Ticket } from './shop';

/** A ticket, and beside it what distri does on it: the task, and what waits on this person. */
export function TicketView({ ticket, task }: { ticket: Ticket; task: TaskRow | null }) {
  return (
    <div className="ticket">
      <section className="thread">
        <h1>{ticket.subject}</h1>
        <div className="dim small">
          {ticket.requester.name} · {ticket.requester.email} · {ticket.at}
        </div>
        <div className="msg">{ticket.body}</div>
      </section>
      <section className="panel">
        <h3>distri on this ticket</h3>
        {task ? <Panel task={task} /> : <p className="dim">No task yet. Send this ticket with desk/send_ticket.mjs.</p>}
      </section>
    </div>
  );
}

function Panel({ task }: { task: TaskRow }) {
  const { questions } = useQuestions();
  const mine = questions.filter((q) => q.taskId === task.id);
  return (
    <div>
      <div className="taskline">
        <span className={`mark ${task.state}`}>{word(task)}</span>
        <span className="dim small">{task.n ? `T${task.n}` : task.id.slice(0, 8)}</span>
      </div>
      {task.step ? <div className="dim small">{task.step}</div> : null}
      {/* The approval: the draft reply and the refund, answered here or on distri's Tasks page; the first answer wins. */}
      {mine.map((q) => (
        <AskCard key={q.callId} question={q} />
      ))}
      {task.needsInput && mine.length === 0 ? (
        <p className="dim small">It waits on someone in Support (or on a look-up a desk will run).</p>
      ) : null}
      {task.error ? <p className="error small">{task.error}</p> : null}
    </div>
  );
}

function word(task: TaskRow): string {
  if (task.needsInput) return '◆ needs an answer';
  switch (task.state) {
    case 'done':
      return 'done';
    case 'failed':
      return 'failed';
    case 'canceled':
      return 'canceled';
    case 'queued':
      return 'queued';
    default:
      return 'working';
  }
}
