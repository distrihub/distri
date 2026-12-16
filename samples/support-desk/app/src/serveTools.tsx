import { useEffect, useState } from 'react';
import * as distriReact from '@distri/react';
import type { DeskTool } from './tools';

/**
 * The one place the desk hands its tools to distri for background tasks.
 *
 * While the desk is open, @distri/react listens on the live feed for client-tool calls this
 * person may take, claims one, runs its handler and sends the result; closing the tab gives
 * back what it held. That part of @distri/react is on its way (it is not in 0.6.0). Until it
 * is there, this component says so, and a member of Support answers look-ups from a terminal
 * (desk/answer_lookup.mjs). When it lands, only this file changes.
 */
type Serve = (tools: DeskTool[]) => { serving: boolean; lastRun?: { tool: string; at: string } };

// The hook's name is the one the design gives; looked up at run time so the desk builds
// against 0.6.0, which does not have it yet.
const useServeBackgroundTools: Serve | undefined = (distriReact as Record<string, unknown>)
  .useServeBackgroundTools as Serve | undefined;

function useNotYet(): ReturnType<Serve> {
  return { serving: false };
}

export function ServeBackgroundTools({ tools, enabled }: { tools: DeskTool[]; enabled: boolean }) {
  const serve = useServeBackgroundTools ?? useNotYet;
  const state = serve(enabled ? tools : []);
  const [names] = useState(() => tools.filter((t) => t.background).map((t) => t.name).join(', '));
  useEffect(() => {
    if (!useServeBackgroundTools) {
      console.info(`[northwind-help] background tools not served yet (${names}): use desk/answer_lookup.mjs`);
    }
  }, [names]);
  if (!enabled) return <span className="dim">distri look-ups off for you</span>;
  if (state.serving) {
    return (
      <span>
        <span className="dot on" /> distri connected
        {state.lastRun ? <span className="dim"> · {state.lastRun.tool} ran here {state.lastRun.at}</span> : null}
      </span>
    );
  }
  return (
    <span title={`Look-ups (${names}) are answered from the terminal until this desk serves them`}>
      <span className="dot" /> distri connected · look-ups from the terminal
    </span>
  );
}
