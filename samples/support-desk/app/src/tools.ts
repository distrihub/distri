import type { BackgroundClientTool } from '@distri/react';
import { findCustomer } from './shop';

/**
 * The tools the desk runs for distri, in this browser, with the support agent's own access.
 *
 * They go to `<DistriProvider tools={…}>` (App.tsx). `parameters` is a JSON Schema. A tool
 * with `background: true` serves workflows too (a task with no chat open): while the desk is
 * open, @distri/react picks up the look-ups this person may take and runs the handler in one
 * tab. A tool that changes something (money, a message) would say `waitsOnPerson: 'approval'`
 * and never run without a click: this desk's only such step, the refund, is the workflow's
 * `approve` step, answered in the panel with AskCard.
 */
export const deskTools: BackgroundClientTool[] = [
  {
    name: 'lookup_customer',
    description: "The customer and their orders, from the shop's admin",
    parameters: {
      type: 'object',
      properties: {
        email: { type: 'string', description: "The customer's email" },
        order_id: { type: 'string', description: 'The order the ticket is about, if any' },
      },
      required: ['email'],
    },
    background: true,
    // Read-only: it runs by itself, as whoever has the desk open.
    handler: (input: { email?: string; order_id?: string }) => findCustomer(input),
  },
];
