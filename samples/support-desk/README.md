# Support desk that asks a person

> **"When my support desk gets a new ticket, look the customer up in the desk, draft a refund and a reply, ask Support to approve, then tell my server the result."**

A shop's support desk sends each new ticket to distri by a signed webhook. A workflow reads the ticket, looks the customer up **in a support agent's open desk** (with that person's own access, so distri needs no key to the shop's customer records), drafts a refund and a reply, and waits for someone in **Support** to approve. Then distri posts the result to the shop's server, signed.

```
desk ──signed POST──▶ distri: support_triage                         ──signed POST──▶ shop
                       classify → lookup_customer → draft → approve → result
                                  (a Support desk     (support_   (Support
                                   runs it)            writer)     approves)
```

## What it sets up

| What | Name | Notes |
|---|---|---|
| Workflow | `support_triage` | Started by the webhook `tickets` (`POST /v1/workflows/hooks/{workspace_id}/tickets`). Each run is a task tagged `ticket:<id>`. |
| Step | `classify` (`llm`) | What the customer wants, and which order. |
| Step | `lookup` (`client_tool`) | Runs `lookup_customer` in the browser of someone in the group `support` who has the desk open. Waits up to 72 h; Support is told after 5 minutes if nobody has picked it up. |
| Agent | `support_writer` | Drafts the refund and the reply (`agent_run`). |
| Step | `approve` (`person`) | "Approve and send" or "Do not refund", for the group `support` only. Answered in the desk's panel, on distri's Tasks page, or from the message Support gets. Others in the workspace can see it, not answer it. |
| Callback | `callback_url` | When the task ends (done, failed, timed out), distri posts `{task_id, status, result, …}` to your server, signed with the desk's secret. |
| Desk app | [`app/`](app) | **Northwind Help**, a React app on `@distri/react`: the inbox, the ticket, and a panel with the task and its approval card. |
| Fake desk | [`desk/`](desk) | `send_ticket.mjs` signs and sends a ticket; `receiver.mjs` takes the callback and checks its signature; `answer_lookup.mjs` answers look-ups from a terminal. Node 18+, no packages. |

## Before you apply it

1. **A group called `support`.** In distri, Settings → Members: put the people who answer tickets in the group `support`.
2. **A connection for the desk.** It holds the webhook's secret, which also signs the callback. Make one named `desk` and keep its id:

   ```bash
   curl -s https://api.distri.dev/v1/connections \
     -H "x-api-key: $DISTRI_API_KEY" -H "x-workspace-id: $DISTRI_WORKSPACE_ID" \
     -H 'content-type: application/json' \
     -d '{"name": "desk", "auth_scope": "workspace", "auth": {"type": "none"},
          "skill_content": "The support desk: its secret signs the ticket webhook and the callback."}'
   ```

3. **An https address for the callback**, on port 443: distri posts results only there. For a trial, run `desk/receiver.mjs` behind a reverse proxy or a tunnel you control.

## Apply it

```bash
distri apply samples/support-desk \
  --set shop_name="Northwind Coffee" \
  --set desk_connection_id=<the connection's id> \
  --set callback_url=https://<your host>/hooks/distri --wait
```

Then make the webhook's secret. It is shown **once**: put it straight into your desk's settings (here, an environment variable) and nowhere else.

```bash
curl -s -X POST https://api.distri.dev/v1/workflows/support_triage/triggers/ticket/secret \
  -H "x-api-key: $DISTRI_API_KEY" -H "x-workspace-id: $DISTRI_WORKSPACE_ID"
# {"secret": "whsec_…"}  → export DESK_WEBHOOK_SECRET=…  (do not paste it into files or chats)
```

Making it again rotates it: the old one keeps working for 10 minutes.

## Run it

```bash
# 1. The receiver (behind your https address)
DESK_WEBHOOK_SECRET=… PORT=8787 node desk/receiver.mjs

# 2. A ticket from the desk
DISTRI_API_URL=https://api.distri.dev DISTRI_WORKSPACE_ID=<workspace id> DESK_WEBHOOK_SECRET=… \
  node desk/send_ticket.mjs desk/tickets/4812.json
# ticket #4812 sent: task … started

# 3. The look-up. In the desk app (below), with the desk open, it runs by itself
#    once @distri/react serves background calls. Until then, as a member of Support:
DISTRI_API_URL=https://api.distri.dev DISTRI_WORKSPACE_ID=<workspace id> DISTRI_API_KEY=<a Support member's key> \
  node desk/answer_lookup.mjs

# 4. Approve: in the desk's panel, or on distri's Tasks page (the task tagged ticket:4812).

# 5. The receiver prints:
# signature ok · task … · done
# { "outcome": "refunded", "amount": 42, "reply": "Hi Priya, …", … }
```

### The desk app

```bash
cd samples/support-desk/app
cp .env.example .env      # VITE_DISTRI_API_URL only; no key goes in a file
npm install && npm run dev
```

Open it, sign in with the workspace id and a Support member's key (kept in that tab only; a real desk gets a short-lived token for its signed-in person from its own server). The inbox marks the tickets distri works, and the ticket's panel shows the task and the approval card ([AskCard](https://github.com/distrihub/distrijs)). The app needs `@distri/react` 0.6.0.

The look-up is the desk's tool [`lookup_customer`](app/src/tools.ts), marked `background: true` so a workflow may use it. Serving background calls from the browser is coming in `@distri/react`; the desk hands its tools over in one place ([`serveTools.tsx`](app/src/serveTools.tsx)), so nothing else changes when it lands.

## Two choices in this sample

- **Support approves in a `person` step**, not in a tool the desk draws. A person step can be answered today from the desk's panel (AskCard), from distri's Tasks page and from the message Support gets. The desk does not need to be open. The desk's own tool is kept for what only the desk can do: the look-up behind the support agent's login. To draw your own approval card instead, make the step `client_tool` with `waits_on_person: "approval"`.
- **The refund and the reply are made by your server, from the callback.** The workflow has no `api_call` steps to the shop: the callback carries the outcome, the amount, the reply and who approved, so distri holds no key to your shop. If you would rather distri refunds and replies itself, add `api_call` steps after `approved`, with the shop's key kept as a workspace secret.

## What the desk sends, and what it gets back

The webhook (`hmac_header`, the replay window on):

| Header | Value |
|---|---|
| `X-Desk-Signature` | `sha256=<hex HMAC-SHA256(secret, "<timestamp>.<body>")>` |
| `X-Desk-Timestamp` | unix seconds; a delivery more than 5 minutes off is refused |
| `X-Desk-Delivery` | the desk's delivery id; the same id again answers with the first task and starts nothing |

distri answers `202 {"task_id", "thread_id"}`. Anything it refuses (an unknown workspace or path, a bad signature, a stale timestamp) gets the same `404`.

The callback:

| Header | Value |
|---|---|
| `X-Distri-Signature` | `t=<unix seconds>,v1=<hex HMAC-SHA256(secret, "<t>.<body>")>` |
| `X-Distri-Delivery` | the same on every retry; distri retries 5 times over an hour |

Check the signature over the raw body before you act on it, and refuse an old `t` (`desk/receiver.mjs` shows how).
