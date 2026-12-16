#!/usr/bin/env node
// The fake desk: sends one ticket to distri's webhook, signed as a real desk does.
//
//   DISTRI_API_URL=https://api.distri.dev DISTRI_WORKSPACE_ID=<workspace id> \
//   DESK_WEBHOOK_SECRET=<the secret distri showed once> \
//   node desk/send_ticket.mjs [desk/tickets/4812.json]
//
// It signs "<timestamp>.<body>" with HMAC-SHA256 and sends:
//   X-Desk-Signature: sha256=<hex>    X-Desk-Timestamp: <unix seconds>    X-Desk-Delivery: <id>
// distri refuses a delivery older or newer than 5 minutes, and answers a repeated delivery id
// with the first delivery's task. The secret is read from the environment and never printed.
import { createHmac, randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

const need = (name) => {
  const v = process.env[name];
  if (!v) {
    console.error(`set ${name} (see the README)`);
    process.exit(2);
  }
  return v;
};

const api = (process.env.DISTRI_API_URL ?? "https://api.distri.dev").replace(/\/+$/, "");
const workspace = need("DISTRI_WORKSPACE_ID");
const secret = need("DESK_WEBHOOK_SECRET");
const path = process.env.DESK_WEBHOOK_PATH ?? "tickets";
const file = process.argv[2] ?? fileURLToPath(new URL("./tickets/4812.json", import.meta.url));

const ticket = JSON.parse(readFileSync(file, "utf8"));
if (process.env.TICKET_ID) ticket.ticket_id = Number(process.env.TICKET_ID) || process.env.TICKET_ID;
const body = JSON.stringify(ticket);
const timestamp = Math.floor(Date.now() / 1000).toString();
const delivery = process.env.DESK_DELIVERY_ID ?? `dlv_${randomUUID()}`;
const signature = createHmac("sha256", secret).update(`${timestamp}.${body}`).digest("hex");

const url = `${api}/v1/workflows/hooks/${encodeURIComponent(workspace)}/${encodeURIComponent(path)}`;
const res = await fetch(url, {
  method: "POST",
  headers: {
    "content-type": "application/json",
    "X-Desk-Signature": `sha256=${signature}`,
    "X-Desk-Timestamp": timestamp,
    "X-Desk-Delivery": delivery,
  },
  body,
});
const text = await res.text();
let answer;
try {
  answer = JSON.parse(text);
} catch {
  answer = text;
}
if (res.status === 202) {
  console.log(`ticket #${ticket.ticket_id} sent: task ${answer.task_id} started (delivery ${delivery})`);
} else if (res.status === 200 && answer?.duplicate) {
  console.log(`ticket #${ticket.ticket_id} was already delivered: task ${answer.task_id}, nothing new started`);
} else {
  console.error(`distri answered ${res.status}: ${typeof answer === "string" ? answer : JSON.stringify(answer)}`);
  console.error("404: the workspace id, the path, the secret or the clock is wrong (distri gives one answer for all four).");
  process.exit(1);
}
