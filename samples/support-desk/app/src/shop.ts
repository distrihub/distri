// The shop's admin and the desk's tickets, faked. desk/shop.mjs holds the same customers for
// the terminal stand-in (desk/answer_lookup.mjs).

export interface Order {
  id: string;
  placed: string;
  delivered: string | null;
  amount: number;
  currency: string;
  items: string[];
}

export interface Customer {
  name: string;
  tier: 'gold' | 'standard';
  customer_since: string;
  refunds_before: number;
  orders: Order[];
}

export const customers: Record<string, Customer> = {
  'priya@example.com': {
    name: 'Priya S.',
    tier: 'gold',
    customer_since: '2024-03-02',
    refunds_before: 0,
    orders: [
      { id: '10931', placed: '2026-12-09', delivered: '2026-12-12', amount: 42.0, currency: 'EUR', items: ['Ethiopia Guji, 1 kg'] },
      { id: '10870', placed: '2026-11-20', delivered: '2026-11-23', amount: 18.0, currency: 'EUR', items: ['House blend, 500 g'] },
    ],
  },
  'tom@example.com': {
    name: 'Tom R.',
    tier: 'standard',
    customer_since: '2025-08-14',
    refunds_before: 1,
    orders: [{ id: '10944', placed: '2026-12-13', delivered: null, amount: 24.5, currency: 'EUR', items: ['Colombia Huila, 500 g'] }],
  },
};

/** What lookup_customer returns: the customer and their orders, or `{found: false}`. */
export function findCustomer({ email, order_id }: { email?: string; order_id?: string }) {
  const c = customers[String(email ?? '').toLowerCase()];
  if (!c) return { found: false as const, email };
  const order = c.orders.find((o) => o.id === String(order_id ?? '')) ?? null;
  return { found: true as const, email, ...c, orders_count: c.orders.length, order };
}

export interface Ticket {
  id: number;
  subject: string;
  requester: { name: string; email: string };
  body: string;
  at: string;
}

export const tickets: Ticket[] = [
  {
    id: 4812,
    subject: 'My order arrived broken, I want my money back',
    requester: { name: 'Priya S.', email: 'priya@example.com' },
    body: "Hi, my bag of Ethiopia Guji (order 10931) was split open when it came, coffee everywhere. I'd like my money back please.",
    at: '10:01',
  },
  {
    id: 4813,
    subject: 'Where is my order 10944?',
    requester: { name: 'Tom R.', email: 'tom@example.com' },
    body: 'I ordered on Saturday and the tracking has not moved. Where is it?',
    at: '10:05',
  },
];
