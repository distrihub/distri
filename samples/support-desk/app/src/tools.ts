import { findCustomer } from './shop';

/**
 * A tool the desk runs for distri, in this browser, with the support agent's own access.
 *
 * The shape is the one the design gives `<DistriProvider tools>`: a name, what it does, its
 * parameters, and a handler. `background: true` lets a workflow (a task with no chat open) use
 * it; without it the tool serves chats only. A tool that changes something (money, a message)
 * would say `waitsOnPerson: 'approval'` and never run without a click: this desk's only such
 * step, the refund, is the workflow's `approve` step, answered in the panel with AskCard.
 */
export interface DeskTool {
  name: string;
  description: string;
  parameters: Record<string, { type: string; description?: string }>;
  background?: boolean;
  handler: (input: Record<string, unknown>) => Promise<unknown> | unknown;
}

export const deskTools: DeskTool[] = [
  {
    name: 'lookup_customer',
    description: "The customer and their orders, from the shop's admin",
    parameters: {
      email: { type: 'string', description: "The customer's email" },
      order_id: { type: 'string', description: 'The order the ticket is about, if any' },
    },
    background: true,
    // Read-only: it runs by itself, as whoever has the desk open.
    handler: (input) => findCustomer(input as { email?: string; order_id?: string }),
  },
];
