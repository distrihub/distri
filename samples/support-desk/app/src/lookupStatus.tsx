import { useBackgroundCalls } from '@distri/react';

/** What distri's look-ups are doing in this tab: served here or off, and the last one that ran. */
export function LookupStatus({ on }: { on: boolean }) {
  const { enabled, running, recent } = useBackgroundCalls();
  if (!on) return <span className="dim">distri look-ups off in this tab</span>;
  if (!enabled) {
    return (
      <span>
        <span className="dot" /> distri look-ups starting…
      </span>
    );
  }
  // The last look-up that ran here to the end: not one that failed or whose claim was lost.
  const last = recent.find((r) => r.outcome !== 'failed' && r.outcome !== 'claim_lost');
  return (
    <span>
      <span className="dot on" /> distri connected
      {running.length > 0 ? <span className="dim"> · {running[0].tool} running here</span> : null}
      {running.length === 0 && last ? (
        <span className="dim">
          {' '}
          · {last.call.tool} ran here {new Date(last.at).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })}
        </span>
      ) : null}
    </span>
  );
}
