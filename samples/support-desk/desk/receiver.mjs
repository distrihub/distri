#!/usr/bin/env node
// The fake desk's receiver: takes distri's callback when a ticket's task ends and checks it
// really came from distri before acting on it.
//
//   DESK_WEBHOOK_SECRET=<the same secret> PORT=8787 node desk/receiver.mjs
//
// distri posts {task_id, workflow, entry_point, status, result, started_at, finished_at, output,
// error} with
//   X-Distri-Signature: t=<unix seconds>,v1=<hex HMAC-SHA256(secret, "<t>.<body>")>
//   X-Distri-Delivery:  <id, the same on every retry>
// distri only calls https addresses on port 443, so put this behind an https address you own
// (a reverse proxy or a tunnel) and give that address as the blueprint's callback_url.
import { createHmac, timingSafeEqual } from "node:crypto";
import { createServer } from "node:http";

const secret = process.env.DESK_WEBHOOK_SECRET;
if (!secret) {
  console.error("set DESK_WEBHOOK_SECRET (see the README)");
  process.exit(2);
}
const port = Number(process.env.PORT ?? 8787);
const path = process.env.CALLBACK_PATH ?? "/hooks/distri";
const TOLERANCE_SECS = 300;
/** The largest body read; a bigger one is refused before its signature is checked. */
const MAX_BODY_BYTES = 1024 * 1024;
const seen = new Set();

/** Whether `header` (t=…,v1=…) signs `body` with the secret, within the time window. */
function verify(header, body, key = secret, now = Math.floor(Date.now() / 1000)) {
  if (!header) return { ok: false, why: "no X-Distri-Signature" };
  const parts = Object.fromEntries(
    header.split(",").map((p) => p.trim().split("=", 2)).filter((kv) => kv.length === 2),
  );
  const t = Number(parts.t);
  if (!Number.isInteger(t)) return { ok: false, why: "no timestamp" };
  if (Math.abs(now - t) > TOLERANCE_SECS) return { ok: false, why: "too old or too new" };
  const expected = createHmac("sha256", key).update(`${t}.`).update(body).digest();
  const given = Buffer.from(parts.v1 ?? "", "hex");
  if (given.length !== expected.length || !timingSafeEqual(given, expected)) {
    return { ok: false, why: "signature does not match" };
  }
  return { ok: true };
}

createServer((req, res) => {
  if (req.method !== "POST" || req.url !== path) {
    res.writeHead(404).end();
    return;
  }
  if (Number(req.headers["content-length"] ?? 0) > MAX_BODY_BYTES) {
    console.log("refused a callback: body too large");
    res.writeHead(413, { connection: "close" }).end();
    req.destroy();
    return;
  }
  const chunks = [];
  let size = 0;
  let tooLarge = false;
  req.on("data", (c) => {
    if (tooLarge) return;
    size += c.length;
    if (size > MAX_BODY_BYTES) {
      tooLarge = true;
      console.log("refused a callback: body too large");
      res.writeHead(413, { connection: "close" }).end();
      req.destroy();
      return;
    }
    chunks.push(c);
  });
  req.on("end", () => {
    if (tooLarge) return;
    const body = Buffer.concat(chunks);
    const check = verify(req.headers["x-distri-signature"], body);
    if (!check.ok) {
      console.log(`refused a callback: ${check.why}`);
      res.writeHead(401).end();
      return;
    }
    const delivery = req.headers["x-distri-delivery"];
    if (delivery && seen.has(delivery)) {
      console.log(`signature ok · delivery ${delivery} again (a retry): already handled`);
      res.writeHead(204).end();
      return;
    }
    let msg;
    try {
      msg = JSON.parse(body.toString("utf8"));
    } catch {
      console.log("refused a callback: signed, but not JSON");
      res.writeHead(400).end();
      return;
    }
    if (!msg || typeof msg !== "object") {
      console.log("refused a callback: signed, but not a JSON object");
      res.writeHead(400).end();
      return;
    }
    if (delivery) seen.add(delivery);
    console.log(`signature ok · task ${msg.task_id} · ${msg.status}`);
    if (msg.status === "done") {
      // The workflow's result. A real desk would check `order_id` and `amount` against its own
      // records first, then refund (only when outcome is "refunded") idempotently on `task_id`,
      // which is signed (the X-Distri-Delivery header is not), post the reply and solve the
      // ticket.
      console.log(JSON.stringify(msg.output ?? null, null, 2));
    } else {
      console.log(JSON.stringify(msg.error ?? null, null, 2));
    }
    res.writeHead(204).end();
  });
}).listen(port, () => console.log(`receiver: POST http://localhost:${port}${path}`));
