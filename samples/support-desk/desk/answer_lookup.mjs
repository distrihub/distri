#!/usr/bin/env node
// Answers the workflow's lookup_customer calls the way the desk app will, from a terminal.
//
// Northwind Help (app/) serves these calls by itself once @distri/react serves background
// client-tool calls. Until then, a member of Support runs this:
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
const workflow = process.env.DISTRI_WORKFLOW ?? "support_triage";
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
  const done = await call("POST", `/agents/${workflow}/complete-tool`, {
    tool_call_id: c.call_id,
    tool_response: {
      tool_call_id: c.call_id,
      tool_name: "lookup_customer",
      parts: [{ part_type: "data", data }],
    },
  });
  console.log(`${c.call_id}: looked up ${c.input?.email ?? "?"} → ${done.status === 200 ? "sent" : `${done.status} ${JSON.stringify(done.body)}`}`);
}
