# Changelog

## Unreleased

- Outbound guard hardening follow-ups (T76): the local-use NAT64 prefix `64:ff9b:1::/48` is refused whatever v4 address it carries (only the well-known `64:ff9b::/96` is judged by its embedded v4), `3fff::/20` (IPv6 documentation, RFC 9637) is refused, and the trusted `/mcp-apps/` MCP client ignores proxy settings like the guarded clients.
- Outbound requests only reach public addresses (T69): `distri_types::net_guard` (re-exported as `distri_core::net_guard`). An HTTP tool call and `POST /request` (`execute_http_request`), a workflow `api_call` step, a remote MCP server, OAuth discovery and client registration for MCP servers and OAuth token requests (`distri-auth`), LLM, speech, image and decision calls to a provider's base URL (chat completions, the Claude and Responses clients, `call_tts`, `call_image_generation`, `HttpDecisionProvider`) and the `/v1/providers/test` probes go only to public internet addresses. Loopback, private, link-local, shared (CGNAT), multicast, reserved and documentation ranges are refused, in IPv4 and IPv6 and in v4-in-v6 forms (mapped, compatible, NAT64, 6to4, Teredo), as are internal host names (`localhost`, `*.local`, `*.internal`, `*.svc`, names of one label). A host is looked up once and the request connects only to the addresses checked; every redirect hop is checked again (10 at most); only `http` and `https`; proxy settings are ignored. A refused request fails with "this URL is not allowed: requests may only go to public internet addresses" (`POST /request` answers 400).
  - **Upgrade note:** a standalone server whose agents or models call services on the same machine or network (an MCP server on `localhost`, a local model endpoint) is refused by default. Set `DISTRI_ALLOW_PRIVATE_FETCH=1` to allow private addresses (tests and local development; `.cargo/config.toml` sets it for `cargo test` and `cargo run` in this repository).
  - **For hosts:** `Guard::current().client()` / `.client_builder()` make a `GuardedClient`, whose only send path checks the URL. A library that needs a plain client for one base URL gets one from `GuardedClientBuilder::build_for_base_url`, or `Guard::reqwest012_client` for reqwest 0.12 (async-openai, oauth2); the base URL is checked when it is built. `ClaudeClient`, `OpenAIResponsesClient` and `HttpDecisionProvider` hold a `GuardedClient`; `call_tts`, `call_image_generation` and `DecisionService::new` take one. `FetchError::is_refused` and `net_guard::is_refused` tell a refusal apart. `net_guard::trust_url_prefix` exempts URLs the operator owns (a host's own MCP apps on loopback, which then follow no redirect); `set_allow_private` is for tests.
- Workflow `result` (T8668): a definition may set `result`, a JSON template over `{input.*}` and `{steps.<id>.*}`. When a run completes it is evaluated once, kept at `context.result` and returned as `result` in `WorkflowRunSummary`. A failed, canceled or parked run, or a definition without the template, has no result (`null`); there is no last-step stand-in. It is evaluated over the run's own input and step outputs only, never `env` or `state`. Step outputs are included as they are, except that a `set_state` step's `state` (the workflow's shared state document) is left out, from each item's output too when the step has `for_each` (its `set` stays); a `code` step's output is whatever its author returns. A resumed run drops a result kept from an earlier completion, also when the run then errors. `WorkflowDefinition::validate_result` (run by `prepare_agent_for_save` and the agent save routes) refuses a template that names `env`, `state` or the legacy `context`.
  - **For hosts:** `WorkflowDefinition` and `WorkflowRunSummary` have a new field; struct literals need `result`.
- `api_call` step errors no longer include the request URL (a failed request, and the `error` of an `expect_status` probe), and the upstream body an error repeats (`HTTP <code> — <body>`, `needs_configure`) is cut after about 1 KB.
- Secrets bound to hosts (T7145): `SecretRecord.allowed_hosts`. When a secret store returns a list, an HTTP request (an agent's HTTP tool, a caller's or the model's, and `POST /request`) sends that secret's `$NAME` only to a URL whose host is listed, with redirects off. A bare entry (`host`, port 443, or `host:port`) allows `https` only; an `http://host[:port]` entry allows plain `http` to that host. Otherwise the call fails with "This secret ($NAME) can only be sent to: a, b. Ask an admin to allow <host>." The host it names is the one the request wrote, never a substituted value, and the send error carries no URL. The refusal is logged with the name, never the value. This holds whatever the run's access: owner, member, end user or sandbox. `Some([])` sends a secret nowhere. `None` (the standalone server's stores, which keep no list) leaves secrets as before. A run env var of the same name is the caller's own value and is not checked. Connections (`x-connection-id`, OAuth, MCP) are unaffected.
  - Provider keys: one rule, `ModelProvider::check_key_destination`, wherever a stored provider key is read: `ModelSettings::hydrate_creds` and the LLM clients' own lookup (`SecretResolver::resolve_provider_key`, used by the chat-completions, Responses and Claude clients). The key goes only to the provider's default endpoint, the endpoint stored in the provider's endpoint secret, or a host on the key's list; otherwise it is not sent and the call fails with the same refusal. `hydrate_creds_admin_set` keeps the old behaviour for settings an admin wrote (the workspace's default model). A provider key missing from the store is taken from the process env as before, except that a store which keeps host lists (`SecretStore::keeps_host_lists`, false by default) allows it only at the provider's default endpoint.
  - A list binds the host, not where in the request the secret goes: list single-tenant hosts (your own API), not shared ones where anyone can receive a request.
  - **For hosts:** `SecretRecord` has a new field; struct literals need `allowed_hosts`. `tools::resolve::resolve_all_tracked` says which values came from the secret store with a list. `distri_types::secret_hosts` has the host rules (`normalize_host_entry`, `host_allowed`, `refusal`). Call `hydrate_creds_admin_set` for admin-written model settings. A host's store should resolve provider endpoint secrets from settings only an admin writes, since the rule trusts them.

- Workflow `client_tool` step: `{type: "client_tool", tool, input, to?, waits_on_person?, notify_after_secs?, deadline_secs?, then?}` parks the run with a `client_tool` pending call (`request: {tool, input, waits_on_person, background: true, audience, notify_at}`). The client's result (complete-tool, or `/answer` when it waits on a person) is the step's output and the run goes on. Deadline: the step's, else the workflow's `pause_deadline`, else 72 h (a chat's client tool keeps 15 min).
- Who may answer: `to` on `client_tool` and `person` steps (`members`, `owner`, `group:<name>`, `role:<role>`, `user:<id>`, `end_user:<id>`; one entry or a list). Default `members` for a run a webhook, schedule or event started, `owner` otherwise. `then` at the deadline: `{to: [..]}` passes the call on once, `"fail"`, `"skip"` or `{skip: <value>}`. The pending call records `audience`, `notify_at` and `escalation` in its `request` (old rows load unchanged).
  - **For hosts:** `AgentOrchestratorBuilder::with_call_access(Arc<dyn CallAccess>)` is asked before a claim, an answer or a completion of a pending call, and before a person step's answer. A refusal reads as an unknown call. The default (`ReadersMayAct`) lets every caller who can read the task act. `WorkflowRunHook::on_passed_on` tells the new audience.
  - **Upgrade note:** `person.to` is now a list when serialized (a single string still loads). `PauseReason` gains `ClientTool`; exhaustive matches need an arm.
- Entry point `tags: ["ticket:{input.ticket_id}", …]`, templated from the input by `EntryPoint::resolve_tags` for the host to put on the run's task.
- Webhook trigger paths: `WorkflowTriggerRegistry::find_webhook_in(workspace_id, path)` resolves within one workspace only; the legacy `find_webhook(path)` index is first-writer-only (a path another owner holds is never overwritten). `register_with_report` says which paths an agent could not take.
- `[tools] sandbox = false`: an agent can opt out of the sandbox tools (Bash, Read, Write, Edit) a host adds to every agent of a sandbox-enabled workspace. Unset leaves it to the workspace; a run's `definition_overrides.tools` cannot clear it; ad-hoc `invoke_agent` workers keep it (#227).
  - **Upgrade note:** `[tools]` rejects unknown keys, so a binary older than #227 cannot read a stored agent definition that sets `sandbox`. Upgrade servers before saving such definitions.
  - **For hosts:** `RunToolProvider::is_sandbox()` has no default; every provider must say whether it adds sandbox tools.

## 0.5.0 - 2026-11-22

The distri CLI and distri-server, released together. `curl -fsSL https://distri.dev/install.sh | sh` installs both on macOS and Linux (x86_64, arm64).

- A2A 1.0: the agent card at `/.well-known/agent-card.json`, 1.0 method names; 0.x method names and the pre-1.0 card at `/.well-known/agent.json` still work for older clients (#187, #190).
- Durable runs: runs park on client tools and resume on any worker (#187).
- `distri apply`: set up agents, workflows and a channel from a blueprint folder; samples in `samples/` (#185).
- Sandbox tools in a thread sandbox (#180), MCP Apps (#183), typed decisions (#137), one usage record per LLM call (#172).
- distri-server is API only; the CLI talks to it or to Distri Cloud (#115).
- Release binaries: one workflow builds the CLI and the server natively for darwin-arm64, darwin-amd64, linux-amd64 and linux-arm64, and publishes `v<version>` (install.sh) and `server-v<version>` (`distri serve`).

## 0.1.0 - 2025-11-25 (First public release)

Say hello to Distri — a composable AI agent runtime you can run as a CLI, a server, or embed as an SDK. Learn more at https://distri.dev.

### Installation
```bash
curl -fsSL https://install.distri.dev/download.sh | sh
```
Installer highlights:
- Auto-detects macOS/Linux and arm64/x86_64, fetches the latest `distrihub/distri` release asset, and installs to `/usr/local/bin` or `~/.local/bin`.
- Overrides: `DISTRI_VERSION`, `DISTRI_INSTALL_DIR`, `DISTRI_REPO`.

### Running Distri as a CLI
- Get help: `distri -h`
- Run an agent: `distri run search_agent --task "who is the prime minister of singapore"`
- Explore commands (not exhaustive): `list`, `list-tools`, `run`, `serve`, `toolcall`, `validate`, `generate-prompt`, `generate-response`, `auth`, `build`, `help`.

### Running Distri as a server
```bash
distri serve
```
Starts `distri-server` (API-only by default). Add `--ui` to enable the web interface. Default API endpoint: `http://localhost:8081/v1`.

### Verify & learn more
- Check install: `distri --version`
- Docs: https://distri.dev/docs/
