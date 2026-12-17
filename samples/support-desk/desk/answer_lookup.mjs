#!/usr/bin/env node
// Answers the workflow's lookup_customer calls the way the desk app will, from a terminal.
//
// @distri/react and @distri/core 0.6.0, which serve these calls from the open desk app
// (Northwind Help, app/), are not on npm yet (the latest there is 0.5.1). Until they are, a
// member of Support answers look-ups with this; once 0.6 is out, the desk app runs them by
// itself while it is open (see the README):
//
//   DISTRI_API_URL=https://api.distri.dev DISTRI_WORKSPACE_ID=<workspace id> \
//   DISTRI_API_KEY=<a key of a member of Support> node desk/answer_lookup.mjs
//
// It lists the open lookup_customer calls this person may take, claims each, runs the same
// look-up the desk runs (the shop's admin, here a fake one), and sends the result back.
import { randomUUID } from "node:crypto";
import { findCustomer } from "./shop.mjs";

const need = (name) => {
  const v = process.env[name];
  if (!v) {
    console.error(`set ${name} (see the README)`);
    process.exit(2);
  }
  return v;
};
const api = (process.env.DISTRI_API_URL ?? "https://api.distri.dev").replace(/\/+$/, "");
const headers = {
  "content-type": "application/json",
  "x-api-key": need("DISTRI_API_KEY"),
  "x-workspace-id": need("DISTRI_WORKSPACE_ID"),
};
const instance = `terminal-${randomUUID()}`;

async function call(method, path, body) {
  const res = await fetch(`${api}/v1${path}`, { method, headers, body: body && JSON.stringify(body) });
  const text = await res.text();
  return { status: res.status, body: text ? JSON.parse(text) : null };
}

const list = await call("GET", "/pending-calls?kind=client_tool&tools=lookup_customer");
if (list.status !== 200) {
  console.error(`listing the calls: ${list.status} ${JSON.stringify(list.body)}`);
  process.exit(1);
}
if (list.body.length === 0) console.log("nothing waits on lookup_customer for you");
for (const c of list.body) {
  const claim = await call("POST", `/pending-calls/${c.call_id}/claim`, { instance_id: instance });
  if (claim.status !== 200) {
    console.log(`${c.call_id}: taken by someone else (${claim.status})`);
    continue;
  }
  const data = findCustomer(c.input ?? {});
  const done = await call("POST", `/pending-calls/${c.call_id}/complete`, { result: data, instance_id: instance });
  console.log(`${c.call_id}: looked up ${c.input?.email ?? "?"} → ${done.status === 200 ? "sent" : `${done.status} ${JSON.stringify(done.body)}`}`);
}
