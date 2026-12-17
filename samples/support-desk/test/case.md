# Use case: a ticket from the desk, approved by Support

**As:** a workspace admin with one member in the group `support`, the Northwind Help desk running (`app/`) and the fake desk (`desk/`).

1. Apply the blueprint (README, "Apply it") and make the webhook's secret.
2. Start the receiver (`node desk/receiver.mjs`) behind an https address, and send a ticket (`node desk/send_ticket.mjs`).
3. The task appears on the Tasks page tagged `ticket:4812`, waiting on `lookup_customer` for Support.
4. A member of Support answers the look-up (Northwind Help with the desk open runs it by itself; without the app, `node desk/answer_lookup.mjs`).
5. The task waits again, on the approval; a member of Support presses **Approve and send** (in the desk's panel or on the Tasks page).

**Expect:**
- the webhook answers 202 with the task id; the same delivery sent twice starts one task;
- a member who is not in Support sees the waiting call on the Tasks page but cannot answer it;
- the receiver prints `signature ok` and a body with `status: done`, `output.outcome: refunded`, `output.amount`, `output.reply` and `output.answered_by` (who pressed the button); `result` is the task's outputs, and `error` is `null`;
- with **Do not refund** instead, the callback has `status: done` and `output.outcome: declined`; a run that fails or times out has `output: null` and `error: {step, message}`;
- the secret is never printed by any script, and never sent to the desk app.
