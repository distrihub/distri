# Support desk that asks a person

> **"When my support desk gets a new ticket, look the customer up in the desk, draft a refund and a reply, ask Support to approve, then tell my server the result."**

A shop's support desk sends each new ticket to distri by a signed webhook. A workflow reads the ticket, looks the customer up **in a support agent's open desk** (with that person's own access, so distri needs no key to the shop's customer records), drafts a refund and a reply, and waits for someone in **Support** to approve. Then distri posts the result to the shop's server, signed.

```
desk ──signed POST──▶ distri: support_triage                         ──signed POST──▶ shop
                       classify → lookup_customer → draft → approve → decide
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
| Step | `decide` (`condition`) | `refunded` when Support pressed "Approve and send", else `declined`. |
| Result | `result` | What a finished run returns: `{outcome, ticket_id, order_id, amount, currency, reply, answered_by}`; `answered_by` is the Support member who approved or declined. |
| Callback | `callback_url` | When the task ends (done, failed, timed out, declined, canceled), distri posts `{task_id, status, result, …, output, error}` to your server, signed with the desk's secret. `output` is the workflow's result for a `done` run (else `null`); `error` is `{step, message}` for a run that did not finish (else `null`). The callback status `declined` means a waiting approval call was declined; Support pressing "Do not refund" here is a `done` run whose `output.outcome` is `declined`. |
| Desk app | [`app/`](app) | **Northwind Help**, a React app on `@distri/react`: the inbox, the ticket, and a panel with the task and its approval card. |
| Fake desk | [`desk/`](desk) | `send_ticket.mjs` signs and sends a ticket; `receiver.mjs` takes the callback and checks its signature; `answer_lookup.mjs` answers look-ups from a terminal. Node 18+, no packages. |

## Before you apply it

Read keys and secrets with `read -s` (nothing is echoed or kept in your shell history) and export them; never put them inline in a command. The steps below that make the connection and the webhook's secret need a workspace owner's or admin's key:

```bash
export DISTRI_WORKSPACE_ID=<workspace id>
read -rs -p 'distri key (owner or admin): ' DISTRI_API_KEY && echo && export DISTRI_API_KEY
```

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

Then make the webhook's secret. It is shown **once**: put it straight into your desk's settings (here, an environment variable) and nowhere else. Making or rotating it needs a workspace owner's or admin's key.

```bash
curl -s -X POST https://api.distri.dev/v1/workflows/support_triage/triggers/ticket/secret \
  -H "x-api-key: $DISTRI_API_KEY" -H "x-workspace-id: $DISTRI_WORKSPACE_ID"
# {"secret": "whsec_…"}: copy it once, then read it into your shell without echoing it
#   (below); do not paste it into files, commands or chats.
```

Making it again rotates it: the old one keeps working for 10 minutes.

## Run it

Secrets again with `read -s`, as above:

```bash
export DISTRI_API_URL=https://api.distri.dev DISTRI_WORKSPACE_ID=<workspace id>
read -rs -p 'Webhook secret: ' DESK_WEBHOOK_SECRET && echo && export DESK_WEBHOOK_SECRET

# 1. The receiver (behind your https address)
PORT=8787 node desk/receiver.mjs

# 2. A ticket from the desk (another terminal, with the same exports)
node desk/send_ticket.mjs desk/tickets/4812.json
# ticket #4812 sent: task … started

# 3. The look-up, as a member of Support (their key, read the same way). Until
#    @distri/react 0.6.0 is on npm this is how look-ups are answered; with 0.6 the desk
#    app (below) runs them by itself while it is open.
read -rs -p 'Support member key: ' DISTRI_API_KEY && echo && export DISTRI_API_KEY
node desk/answer_lookup.mjs

# 4. Approve: in the desk's panel, or on distri's Tasks page (the task tagged ticket:4812).

# 5. The receiver prints:
# signature ok · task … · done
# { "outcome": "refunded", "amount": 42, "reply": "Hi Priya, …", … }   (the callback's output)
```

### The desk app

```bash
cd samples/support-desk/app
cp .env.example .env      # VITE_DISTRI_API_URL only; no key goes in a file
npm install && npm run dev
```

> **Warning: the sign-in screen is for a local trial only.** A real desk never asks its people
> for a distri API key. Its own server signs the support agent in and hands the browser a
> short-lived token (or an end-user token) for that person. If you try the sample with a pasted
> key, use the member key with the fewest permissions you can (a member of Support, never an
> owner's or admin's key), on your own machine. The key stays in that tab (sessionStorage) and is
> never written to a file.

Open it and sign in with the workspace id and that key. The inbox marks the tickets distri works, and the ticket's panel shows the task and the approval card ([AskCard](https://github.com/distrihub/distrijs)).

**`@distri/react` and `@distri/core` 0.6.0 are not on npm yet** (the latest there is 0.5.1), and the app is pinned to 0.6.0, so `npm install` fails until they are released. Until then, answer look-ups with `node desk/answer_lookup.mjs` (step 3 above), and to try the app, build it against a local distrijs checkout:

```bash
git clone https://github.com/distrihub/distrijs && cd distrijs
pnpm install && for p in core state react; do (cd packages/$p && pnpm build && pnpm pack --pack-destination /tmp/distri-packs); done
cd <this sample>/app
npm pkg set dependencies.@distri/core=file:/tmp/distri-packs/distri-core-0.6.0.tgz \
  dependencies.@distri/react=file:/tmp/distri-packs/distri-react-0.6.0.tgz \
  overrides.@distri/state=file:/tmp/distri-packs/distri-state-0.6.0.tgz \
  overrides.@distri/core=file:/tmp/distri-packs/distri-core-0.6.0.tgz
npm install && npm run dev      # do not commit the changed package.json
```

The look-up is the desk's tool [`lookup_customer`](app/src/tools.ts), marked `background: true` so a workflow may use it. The desk passes its tools to `<DistriProvider tools={…}>` ([`App.tsx`](app/src/App.tsx)): with `@distri/react` 0.6, while the desk is open, it picks up the look-ups this person may take, runs `lookup_customer` in exactly one open tab and sends its result. The sidebar shows what ran here ([`lookupStatus.tsx`](app/src/lookupStatus.tsx), with `useBackgroundCalls`), and "let distri look up here" turns serving off for this tab.

## Three choices in this sample

- **Support approves in a `person` step**, not in a tool the desk draws. A person step can be answered today from the desk's panel (AskCard), from distri's Tasks page and from the message Support gets. The desk does not need to be open. The desk's own tool is kept for what only the desk can do: the look-up behind the support agent's login. To draw your own approval card instead, make the step `client_tool` with `waits_on_person: "approval"`.
- **The refund and the reply are made by your server, from the callback.** The workflow has no `api_call` steps to the shop: the callback's `output` (the workflow's `result`) carries the outcome, the amount, the reply and who answered, so distri holds no key to your shop. Act only on a `done` callback whose `output.outcome` is `refunded`; `amount` and `reply` are the draft, also present when Support declined. If you would rather distri refunds and replies itself, add `api_call` steps after `decide`, with the shop's key kept as a workspace secret.
- **Your server checks the refund against its own records.** Before it refunds from a callback, the shop's server looks up `output.order_id` itself and checks that the order belongs to the ticket's customer and that `output.amount` is no more than what was paid (and within your refund policy). The rule in `support_writer`'s prompt (never more than the order's amount) guides the draft; it is not a control. A model can be wrong, and a ticket's text is written by whoever sent it.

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
| `X-Distri-Delivery` | the same on every try; distri tries 5 times in all, at about 1, 6, 16, 36 and 61 minutes after the run ends |

The body: `{task_id, workflow, entry_point, status, result, started_at, finished_at, output, error}`. `result` is the task's outputs; read the workflow's result from `output`.

Check the signature over the raw body before you act on it, refuse an old `t` and a body over a size you expect (`desk/receiver.mjs` shows how). Make the refund idempotent on `task_id`, which is inside the signed body; the `X-Distri-Delivery` header is not signed.
