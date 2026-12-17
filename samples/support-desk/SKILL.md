---
name: distri-support-desk
description: Connect the user's support desk to distri so new tickets start a workflow that looks the customer up in the desk, drafts a refund and a reply, asks the Support group to approve, and posts a signed result back. Use when the user wants tickets from a helpdesk or their own desk worked by an agent with a person approving.
---

# Connect a support desk to distri

1. Check `distri --version`; install with `curl -fsSL https://distri.dev/install.sh | sh` if missing. Sign in with `distri login`, or use `DISTRI_API_KEY`.
2. Ask the user for the shop's name and the https address on their server that should receive results (`callback_url`). Find their desk's webhook settings page in the repository or ask.
3. Make the connection `desk` (README, "Before you apply it") and keep its id. Tell the user to put the people who answer tickets in the group `support` (Settings → Members).
4. Run `distri apply support-desk --json --set shop_name=… --set desk_connection_id=… --set callback_url=…`.
5. Make the webhook's secret (README, "Apply it"). It is shown once: have the user paste it straight into the desk's signing-secret setting. Never write it into a file, a commit or a message.
6. Give the user the webhook address `https://api.distri.dev/v1/workflows/hooks/<workspace id>/tickets` and the headers the desk must send (README, "What the desk sends").
7. Show the receiver in `desk/receiver.mjs` as the way to check `X-Distri-Signature` on their server.
