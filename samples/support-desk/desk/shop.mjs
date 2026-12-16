// The shop's admin, faked: what lookup_customer reads behind the support agent's login.
// app/src/shop.ts holds the same records for the desk app.
export const customers = {
  "priya@example.com": {
    name: "Priya S.",
    tier: "gold",
    customer_since: "2024-03-02",
    refunds_before: 0,
    orders: [
      { id: "10931", placed: "2026-12-09", delivered: "2026-12-12", amount: 42.0, currency: "EUR", items: ["Ethiopia Guji, 1 kg"] },
      { id: "10870", placed: "2026-11-20", delivered: "2026-11-23", amount: 18.0, currency: "EUR", items: ["House blend, 500 g"] },
    ],
  },
  "tom@example.com": {
    name: "Tom R.",
    tier: "standard",
    customer_since: "2025-08-14",
    refunds_before: 1,
    orders: [{ id: "10944", placed: "2026-12-13", delivered: null, amount: 24.5, currency: "EUR", items: ["Colombia Huila, 500 g"] }],
  },
};

/** lookup_customer: the customer and their orders, or {found: false}. */
export function findCustomer({ email, order_id }) {
  const c = customers[String(email ?? "").toLowerCase()];
  if (!c) return { found: false, email };
  const order = c.orders.find((o) => o.id === String(order_id ?? "")) ?? null;
  return { found: true, email, ...c, orders_count: c.orders.length, order };
}
