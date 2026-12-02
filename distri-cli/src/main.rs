use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use distri::{print_stream_verbose, AgentStreamClient, BuildHttpClient, Distri, DistriClientApp};
use tokio::fs;

mod apply;
mod chat;
mod commands;
mod config;
mod credentials;
mod integrate;
mod launcher;
mod logging;
mod login;
mod manifest;
mod push;
mod registries;
mod threads;
mod tools;
mod traces;
mod tui;
mod tui_chat;

use chat::run_interactive_chat;
use commands::{
    handle_connections_command, handle_models_command, handle_profile_command,
    handle_prompts_command, handle_providers_command, handle_secrets_command,
    handle_skills_command, push_file,
};
use config::resolve_workspace;
use distri::run::{build_run_params, resolve_agent_name, RunOptions};
use distri_cli::permissions::{PermissionEngine, PermissionMode};
use threads::resolve_resume_arg;
use tools::{register_all, register_approval_handler, register_script_tools};

#[derive(Parser, Debug, Clone)]
#[clap(author, version, about)]
struct Cli {
    /// Optional base URL (defaults to DISTRI_BASE_URL)
    #[clap(long)]
    base_url: Option<String>,

    /// Path to distri.toml (defaults to current directory)
    #[clap(long)]
    config: Option<PathBuf>,

    /// Verbose output (forwarded to distri-server for serve)
    #[clap(long, short, global = true)]
    verbose: bool,

    /// Permission mode for local tools (overrides DISTRI_PERMISSION_MODE and
    /// distri.toml [permissions] mode)
    #[clap(long, global = true, value_enum)]
    permission_mode: Option<PermissionMode>,

    #[clap(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug, Clone)]
enum Commands {
    /// Open interactive chat with an agent (default)
    Tui {
        #[clap(help = "Agent name (defaults to 'distri')")]
        agent: Option<String>,
        /// Resume thread by ID, or "last" for most recent
        #[clap(long)]
        resume: Option<String>,
        /// JSON definition overrides: {"dynamic_tools": [...], "model": "..."}
        #[clap(long)]
        overrides: Option<String>,
    },

    /// Run a single task against an agent
    Run {
        #[clap(
            long,
            help = "Agent name, or name@N to run a saved version (defaults to 'distri_runner')"
        )]
        agent: Option<String>,
        #[clap(long, help = "Task text to send", required = true)]
        task: String,
        /// JSON context: {"envs": {"KEY": "value"}, "secrets": {"KEY": "value"}}
        /// Envs are available to tools via REQUEST_BASE_URL, REQUEST_AUTH_TOKEN etc.
        #[clap(long, help = "JSON context with envs and secrets")]
        context: Option<String>,
        /// Resume thread by ID, or "last" for most recent
        #[clap(long)]
        resume: Option<String>,
        /// JSON definition overrides: {"dynamic_tools": [...], "model": "..."}
        #[clap(long)]
        overrides: Option<String>,
        /// Explicit task ID for this execution (used by deepagent containers).
        /// Falls back to DISTRI_TASK_ID env var, then auto-generated.
        #[clap(long)]
        task_id: Option<String>,
        /// Explicit thread ID — the A2A `contextId` (alias for --resume, used by
        /// deepagent containers). Falls back to DISTRI_THREAD_ID env var.
        #[clap(long, alias = "context-id")]
        thread_id: Option<String>,
        /// W3C traceparent header for distributed tracing.
        #[clap(long)]
        traceparent: Option<String>,
        /// Search tag to attach to this run's traces and thread, as key=value.
        /// Repeatable: --tag team=growth --tag env=prod
        #[clap(long = "tag", value_name = "KEY=VALUE")]
        tags: Vec<String>,
        /// Extra HTTP header to send with the request, as key=value.
        /// Repeatable: --header x-trace-source=cli
        #[clap(long = "header", value_name = "KEY=VALUE")]
        headers: Vec<String>,
        /// Non-interactive A2A mode: print the protocol JSON (the
        /// `SendMessage` result, or one JSON-RPC frame per line with --stream).
        /// Any of --json/--stream/--async/--metadata/--data-part/--extensions
        /// switches `run` to this mode: a plain A2A send, no local tools.
        #[clap(long)]
        json: bool,
        /// A2A mode: `SendStreamingMessage`, one line per frame
        #[clap(long)]
        stream: bool,
        /// A2A mode: return once the task exists (prints its id); the run goes on
        #[clap(long = "async")]
        async_: bool,
        /// A2A mode: request metadata (inline JSON, @file, a path, or -)
        #[clap(long, value_name = "JSON|FILE|-")]
        metadata: Option<String>,
        /// A2A mode: add a DataPart (inline JSON, @file, a path, or -). Repeatable.
        #[clap(long = "data-part", value_name = "JSON|FILE|-")]
        data_parts: Vec<String>,
        /// A2A mode: extensions to activate (`A2A-Extensions`), names
        /// (event-stream, client-tools, durable-runs, …) or URIs, comma-separated.
        /// None: standard A2A.
        #[clap(long, value_delimiter = ',')]
        extensions: Vec<String>,
    },

    /// Every run you have going (sub-agents and background forks as a
    /// tree): attach to one to watch it live, answer what it is waiting
    /// on, detach and it keeps going.
    Sessions {
        /// Only runs on this thread
        #[clap(long)]
        thread: Option<String>,
        /// The agent new messages go to (default: distri)
        #[clap(long)]
        agent: Option<String>,
    },

    /// Tasks (A2A): list, get, cancel, subscribe, pending calls, push configs
    Tasks(distri_cli::tasks_cli::TasksArgs),

    /// Agent-related commands (defaults to list)
    Agents {
        #[clap(subcommand)]
        command: Option<AgentsCommands>,
    },

    /// Tool-related commands (defaults to list)
    Tools {
        #[clap(subcommand)]
        command: Option<ToolsCommands>,
    },

    /// Prompt template related commands (defaults to list)
    Prompts {
        #[clap(subcommand)]
        command: Option<PromptsCommands>,
    },

    /// Skill related commands (defaults to list)
    Skills {
        #[clap(subcommand)]
        command: Option<SkillsCommands>,
    },

    /// Set up an agent, its workflows and where it lives from a blueprint: a folder with a
    /// `blueprint.toml`, a published sample URL, or a sample name (`distri apply --list`).
    Apply {
        /// Blueprint folder, sample URL or sample name.
        target: Option<String>,
        /// A value for one of the blueprint's params: `--set health_url=https://…`.
        #[clap(long = "set", value_name = "NAME=VALUE")]
        set: Vec<String>,
        /// Show the plan; create nothing.
        #[clap(long)]
        dry_run: bool,
        /// Print the server's JSON (for coding agents).
        #[clap(long)]
        json: bool,
        /// Wait until the steps that need a person (connect Telegram, OAuth) are done.
        #[clap(long)]
        wait: bool,
        /// Run the blueprint's test once applied (after --wait when given).
        #[clap(long)]
        test: bool,
        /// List the samples the server ships.
        #[clap(long)]
        list: bool,
        /// Print the blueprint folder as one JSON document (what `apply` sends); no server.
        #[clap(long)]
        export: bool,
    },

    /// Sync the entire `agents/`, `skills/`, `templates/` tree to the
    /// current workspace. With no arg runs from the current directory.
    Push {
        /// Optional sub-path. When omitted, walks `./agents`, `./skills`,
        /// `./templates`. When given a folder named `agents`/`skills`/
        /// `templates`, pushes only that resource. When given a deeper
        /// path (e.g. `skills/my-skill`), pushes that single item.
        path: Option<PathBuf>,
        /// Print what would be pushed without uploading.
        #[clap(long)]
        dry_run: bool,
    },

    /// Pull every agent/skill/template from the workspace into the
    /// `agents/`, `skills/`, `templates/` convention layout.
    Checkout {
        /// Output directory. Defaults to current dir; refuses to overwrite
        /// non-empty dirs unless --force is set.
        #[clap(long, short)]
        out: Option<PathBuf>,
        /// Limit checkout to a single resource type.
        #[clap(long, value_enum, default_value_t = CheckoutScope::All)]
        scope: CheckoutScope,
        /// Allow checkout into a non-empty directory (overwrites).
        #[clap(long)]
        force: bool,
    },

    /// Search external skill registries (skillsmp.com, GitHub, …).
    Search {
        /// Search query.
        query: String,
        /// Only search this registry (otherwise: all configured).
        #[clap(long)]
        registry: Option<String>,
    },

    /// Install a skill from a registry into the current workspace.
    /// Format: `<name>@<registry>` (e.g. `pdf-processing@anthropic`).
    Install {
        /// `<name>@<registry>` reference.
        reference: String,
    },

    /// Manage external skill registries (add, remove, list).
    Registry {
        #[clap(subcommand)]
        command: RegistryCommands,
    },

    /// Connection management commands (defaults to list)
    Connections {
        #[clap(subcommand)]
        command: Option<ConnectionsCommands>,
    },
    /// Secret management commands (defaults to list)
    Secrets {
        #[clap(subcommand)]
        command: Option<SecretsCommands>,
    },
    /// LLM provider management — configure, list, delete workspace providers
    Providers {
        #[clap(subcommand)]
        command: Option<ProvidersCommands>,
    },
    /// Model management — get/set the workspace's default model
    Models {
        #[clap(subcommand)]
        command: Option<ModelsCommands>,
    },
    /// Thread management commands (defaults to list)
    Threads {
        #[clap(subcommand)]
        command: Option<ThreadsCommands>,
    },

    /// Help while you wire an agent into your app (watch its calls live)
    Integrate {
        #[clap(subcommand)]
        command: integrate::IntegrateCommands,
    },

    /// Trace inspection commands (defaults to list)
    Traces {
        #[clap(subcommand)]
        command: Option<TracesCommands>,
    },

    /// Auto-optimization commands (analyze traces, suggest improvements)
    Optimize {
        #[clap(subcommand)]
        command: OptimizeCommands,
    },

    /// Manage authentication profiles
    Profile {
        #[clap(subcommand)]
        command: ProfileCommands,
    },

    /// Login to Distri Cloud and configure workspace
    Login {
        #[clap(long, help = "Email address")]
        email: Option<String>,
        #[clap(long, help = "Skip workspace selection (use default)")]
        skip_workspace: bool,
        #[clap(
            long,
            help = "Profile name to save credentials into (default: \"default\")"
        )]
        profile: Option<String>,
    },

    /// Start the local server (delegates to distri-server)
    Serve {
        #[clap(long)]
        host: Option<String>,
        /// Port distri-server listens on.
        #[clap(long, default_value_t = 7777)]
        port: u16,
        /// Run headless (do not open the web UI automatically)
        #[clap(long, help = "Skip opening the web UI in your browser")]
        headless: bool,
        /// Don't resolve or serve the UI bundle.
        #[clap(long)]
        no_ui: bool,
        /// Pin a specific distri-server version (e.g. 0.3.8).
        #[clap(long)]
        server_version: Option<String>,
        /// Pin a specific UI bundle version (e.g. 0.3.8).
        #[clap(long)]
        ui_version: Option<String>,
        /// Don't open the browser after launch.
        #[clap(long)]
        no_browser: bool,
    },

    /// Pull the latest distri-server and UI within the compat range.
    Update {
        /// Allow pre-release versions.
        #[arg(long)]
        pre: bool,
    },

    /// Print installed distri-cli, distri-server, and distri-ui versions.
    Version,

    /// Wipe ~/.distri/{bin,ui,cache}.
    Uninstall,
}

#[derive(Subcommand, Debug, Clone)]
enum AgentsCommands {
    /// List agents from the server
    List,
    /// The agent's public A2A card (what any A2A client sees)
    Card {
        #[clap(help = "Agent name, or name@N for a saved version")]
        agent: String,
        /// The authenticated extended card (`GetExtendedAgentCard`)
        #[clap(long)]
        extended: bool,
        /// Print the card JSON
        #[clap(long)]
        json: bool,
    },
    /// The agent's saved versions (number, date, breaking, note); run one
    /// with `distri run --agent name@N`
    Versions {
        #[clap(help = "Agent name")]
        agent: String,
        /// Print the versions as JSON
        #[clap(long)]
        json: bool,
    },
    /// Delete an agent by name or ID
    Delete {
        #[clap(help = "Agent name or UUID")]
        agent: String,
        /// Skip confirmation prompt
        #[clap(long, short, help = "Skip confirmation prompt")]
        yes: bool,
    },
    /// Push agent definition(s) to the server from a file or directory
    Push {
        #[clap(help = "Path to an agent definition file (.md or .json) or directory")]
        path: PathBuf,
        /// Push all agent files in a directory (required when path is a directory)
        #[clap(long, help = "Push all agent files (.md, .json) in the directory")]
        all: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
enum ToolsCommands {
    /// List tools (merging remote and local external tools when applicable)
    List {
        #[clap(long, help = "Filter substring")]
        filter: Option<String>,
        #[clap(long, help = "Agent to inspect for local tools (optional)")]
        agent: Option<String>,
    },
    /// Scaffold a script tool at `.distri/tools/<name>.ts` (or `~/.distri/tools/` with --user)
    New {
        #[clap(help = "Tool name")]
        name: String,
        #[clap(long, help = "Create it in ~/.distri/tools/ instead of the project")]
        user: bool,
    },
    /// Type-check script tools (`deno check`) and their input schemas
    Check {
        #[clap(help = "Tool name (or script file name); default: every script tool")]
        name: Option<String>,
    },
    /// Run a script tool locally, without an agent
    Test {
        #[clap(help = "Tool name (or script file name)")]
        name: String,
        #[clap(help = "Tool input as JSON (default empty object)")]
        input: Option<String>,
    },
    /// Call a tool directly via the server
    Invoke {
        #[clap(help = "Tool name to call")]
        name: String,
        #[clap(long, help = "Tool input as JSON (default empty object)")]
        input: Option<String>,
        #[clap(long, help = "Optional session id")]
        session: Option<String>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum ProfileCommands {
    /// List all profiles
    List,
    /// Set the active profile
    Use {
        #[clap(help = "Profile name")]
        name: String,
    },
    /// Show profile values (active profile if no name given)
    Show {
        #[clap(help = "Profile name (defaults to active)")]
        name: Option<String>,
    },
    /// Delete a profile
    Delete {
        #[clap(help = "Profile name")]
        name: String,
        #[clap(long, short, help = "Skip confirmation prompt")]
        yes: bool,
    },
    /// Manage credential keys within a profile
    Config {
        #[clap(subcommand)]
        command: ProfileConfigCommands,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum ProfileConfigCommands {
    /// Set one or more credential keys on a profile
    Set {
        #[clap(long, help = "Target profile (defaults to active)")]
        profile: Option<String>,
        #[clap(long, help = "API key")]
        api_key: Option<String>,
        #[clap(long, help = "Workspace ID (UUID)")]
        workspace_id: Option<String>,
        #[clap(long, help = "API URL")]
        api_url: Option<String>,
    },
    /// Remove one or more credential keys from a profile
    Unset {
        #[clap(long, help = "Target profile (defaults to active)")]
        profile: Option<String>,
        #[clap(long, help = "Remove api_key")]
        api_key: bool,
        #[clap(long, help = "Remove workspace_id")]
        workspace_id: bool,
        #[clap(long, help = "Remove api_url")]
        api_url: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum PromptsCommands {
    /// List prompt templates from the server
    List,
    /// Push prompt templates from a file or directory
    Push {
        #[clap(help = "Path to a .hbs file or directory containing .hbs template files")]
        path: PathBuf,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum SkillsCommands {
    /// List skills from the server
    List {
        /// Show all skills (including public and system)
        #[clap(short, long, help = "Show all skills including public and system")]
        all: bool,
    },
    /// Push skill(s) to the server from a file or directory
    Push {
        #[clap(help = "Path to a SKILL.md file, a skill folder, or a directory of skills")]
        path: PathBuf,
        /// Push all skill files in a directory
        #[clap(long, help = "Push every skill in the given directory")]
        all: bool,
    },
}

/// Scope filter for `distri checkout`.
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckoutScope {
    Agents,
    Skills,
    Templates,
    All,
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum RegistryCommands {
    /// List configured registries.
    List,
    /// Add a registry. Type is one of: skillsmp, github, git, local, http.
    Add {
        /// Friendly name (referenced as `<name>@<registry>`).
        name: String,
        /// Registry type.
        #[clap(long)]
        kind: String,
        /// Source URL.
        url: String,
        /// Optional API key (used for the `skillsmp` type).
        #[clap(long)]
        api_key: Option<String>,
    },
    /// Remove a registry by name.
    Remove { name: String },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum ConnectionsCommands {
    /// List all connections
    List,
    /// Get a valid access token for a connection
    Token {
        #[clap(help = "Connection ID")]
        connection_id: String,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum SecretsCommands {
    /// List all secrets (values are masked)
    List,
    /// Set a secret value
    Set {
        #[clap(help = "Secret key")]
        key: String,
        #[clap(help = "Secret value")]
        value: String,
    },
    /// Delete a secret
    Delete {
        #[clap(help = "Secret key")]
        key: String,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum ProvidersCommands {
    /// List configured providers (default).
    List,
    /// Create or update a provider — saves the provided secrets
    /// against the canonical key names the provider expects (e.g.
    /// `--secret AZURE_AI_FOUNDRY_API_KEY=…
    ///  --secret AZURE_AI_FOUNDRY_ENDPOINT=…` for `azure_ai_foundry`).
    /// Pass `--default-model "<provider>/<model>"` to also pin the
    /// workspace default in the same call.
    Set {
        /// Provider id (e.g. `openai`, `azure_ai_foundry`,
        /// `custom_microsoft_foundry`).
        provider_id: String,
        /// `KEY=VALUE` pairs — repeat for multiple secrets.
        #[clap(long = "secret", value_parser = parse_kv)]
        secrets: Vec<(String, String)>,
        /// Optional `provider/model` to set as the workspace default
        /// model in the same call.
        #[clap(long)]
        default_model: Option<String>,
    },
    /// Delete a provider — clears its secrets and (for custom
    /// providers) the `workspace.settings.custom_providers` entry.
    Delete { provider_id: String },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum ModelsCommands {
    /// List models grouped by provider, with configuration status (default).
    List,
    /// Get the workspace's default model.
    GetDefault,
    /// Set the workspace's default model. Format: `provider/model`
    /// (e.g. `azure_ai_foundry/gpt-5.4`). Pass an empty string to
    /// clear.
    SetDefault { provider_model: String },
}

fn parse_kv(s: &str) -> Result<(String, String), String> {
    s.split_once('=')
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .ok_or_else(|| format!("expected `KEY=VALUE`, got `{s}`"))
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum ThreadsCommands {
    /// List all threads
    List,
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum TracesCommands {
    /// List recent traces
    List {
        #[clap(long, default_value = "20")]
        limit: i64,
        /// Filter by agent id/name.
        #[clap(long)]
        agent: Option<String>,
        /// Filter by tag (key=value). Repeatable: --tag team=growth --tag env=prod
        #[clap(long = "tag", value_name = "KEY=VALUE")]
        tags: Vec<String>,
    },
    /// Show trace detail with Gantt chart
    Show {
        /// Trace ID, span ID, or thread ID (optional when --latest is used)
        #[clap(help = "Trace ID, span ID, or thread ID")]
        id: Option<String>,
        /// Show the most recent trace
        #[clap(long)]
        latest: bool,
        /// Filter by span name or ID
        #[clap(long)]
        span: Option<String>,
        /// Verbose: show span IDs and input/output summaries
        #[clap(short, long)]
        verbose: bool,
    },
    /// Export trace as a replay fixture (JSON with LLM call pairs)
    Export {
        /// Trace ID to export
        #[clap(help = "Trace ID to export")]
        trace_id: Option<String>,
        /// Export the most recent trace
        #[clap(long)]
        latest: bool,
        /// Output file path (defaults to stdout)
        #[clap(long, short)]
        output: Option<String>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum OptimizeCommands {
    /// Analyze recent traces for an agent
    Analyze {
        /// Agent ID to analyze
        #[clap(long)]
        agent: Option<String>,
        /// Number of recent traces to analyze
        #[clap(long, default_value = "50")]
        lookback: i64,
        /// Output format: text or json
        #[clap(long, default_value = "text")]
        format: String,
    },
    /// Suggest improvements based on trace analysis
    Suggest {
        /// Agent ID to analyze
        #[clap(long)]
        agent: Option<String>,
        /// Target a specific skill for improvement
        #[clap(long)]
        target: Option<String>,
    },
    /// Run an optimization loop (analyze → mutate → evaluate → keep/discard)
    Loop {
        /// Maximum iterations
        #[clap(long, default_value = "10")]
        iterations: usize,
        /// Agent ID to optimize
        #[clap(long)]
        agent: Option<String>,
        /// Dry run — don't commit changes
        #[clap(long)]
        dry_run: bool,
    },
}

/// Typed context passed via `--context` JSON.
/// Accepts `envs`, `env_vars`, and `secrets` — all merge into env_vars.
#[derive(Debug, Clone, Default, serde::Deserialize)]
struct RunContext {
    #[serde(default)]
    envs: std::collections::HashMap<String, String>,
    #[serde(default)]
    env_vars: std::collections::HashMap<String, String>,
    #[serde(default)]
    secrets: std::collections::HashMap<String, String>,
}

pub(crate) const COLOR_RESET: &str = "\x1b[0m";
pub(crate) const COLOR_BRIGHT_GREEN: &str = "\x1b[92m";
pub(crate) const COLOR_BRIGHT_MAGENTA: &str = "\x1b[95m";
pub(crate) const COLOR_BRIGHT_YELLOW: &str = "\x1b[93m";
pub(crate) const COLOR_GRAY: &str = "\x1b[90m";

#[tokio::main]
async fn main() -> Result<()> {
    dotenv::dotenv().ok();

    let level = std::env::var("DISTRI_LOG").unwrap_or_else(|_| "info".to_string());
    logging::init_logging(&level);

    let cli = parse_cli_with_default_serve();

    let command = cli.command.clone().unwrap_or(Commands::Tui {
        agent: None,
        resume: None,
        overrides: None,
    });

    if let Commands::Serve {
        host,
        port,
        headless,
        no_ui,
        server_version,
        ui_version,
        no_browser,
    } = &command
    {
        run_distri_server(
            &cli,
            host.clone(),
            *port,
            *headless,
            *no_ui,
            server_version.clone(),
            ui_version.clone(),
            *no_browser,
        )
        .await?;
        return Ok(());
    }

    // Run one-time migration of legacy ~/.distri/config keys to ~/.distri/credentials
    let _ = crate::credentials::migrate_legacy_config();
    let mut config = crate::credentials::load_config_with_profile();
    if let Some(base_url) = cli.base_url.as_deref() {
        config.base_url = base_url.trim_end_matches('/').to_string();
    }

    let base_url = config.base_url.clone();

    if cli.verbose {
        println!("Distri Client Config {config:#?}");
    }
    let client = Distri::from_config(config.clone());
    let workspace = resolve_workspace(&cli.config);

    let mut app = DistriClientApp::from_config(config.clone());

    match command {
        Commands::Tui {
            agent,
            resume,
            overrides,
        } => {
            let extra_tools = parse_cli_overrides(overrides.as_deref())
                .dynamic_tools
                .unwrap_or_default();
            let agent_name = agent.unwrap_or_else(|| "distri".to_string());
            if tui::available() {
                tui_chat::run_tui_chat(
                    &mut app,
                    &config,
                    tui_chat::TuiChatOptions {
                        agent: agent_name,
                        resume,
                        extra_tools,
                        permission_mode: cli.permission_mode,
                        distri_toml: cli.config.clone(),
                        open_runs: false,
                        thread: None,
                    },
                )
                .await?;
            } else {
                run_interactive_chat(
                    &mut app,
                    &config,
                    &base_url,
                    agent_name,
                    cli.verbose,
                    resume,
                    extra_tools,
                    cli.permission_mode,
                )
                .await?;
            }
        }
        Commands::Run {
            agent,
            task,
            context,
            resume,
            overrides,
            task_id,
            thread_id,
            traceparent,
            tags,
            headers,
            json,
            stream,
            async_,
            metadata,
            data_parts,
            extensions,
        } => {
            let a2a_mode = json
                || stream
                || async_
                || metadata.is_some()
                || !data_parts.is_empty()
                || !extensions.is_empty();
            if a2a_mode {
                let header_map = parse_key_value_pairs(&headers);
                if !header_map.is_empty() {
                    config.headers = Some(header_map);
                }
                let raw_client = Distri::from_config(config.clone());
                let agent = distri_cli::tasks_cli::resolve_agent(agent.as_deref());
                distri_cli::tasks_cli::run_raw_send(
                    &raw_client,
                    distri_cli::tasks_cli::RawSend {
                        agent,
                        text: Some(task),
                        data_parts,
                        metadata,
                        context_id: thread_id
                            .or_else(|| std::env::var("DISTRI_THREAD_ID").ok())
                            .or_else(|| resume.as_ref().map(|r| resolve_resume_arg(r))),
                        task_id,
                        stream,
                        async_,
                        json,
                        extensions: distri_cli::tasks_cli::extension_uris(&extensions),
                    },
                )
                .await?;
                return Ok(());
            }
            let cli_overrides = parse_cli_overrides(overrides.as_deref());
            let override_model = cli_overrides.model.clone();
            let extra_tools = cli_overrides.dynamic_tools.unwrap_or_default();
            let tag_map = parse_key_value_pairs(&tags);
            let header_map = parse_key_value_pairs(&headers);
            // Pre-resolve thread_id: explicit --thread-id > DISTRI_THREAD_ID env
            // > --resume. RunOptions only has a single thread_id field and its
            // own env fallback (DISTRI_THREAD_ID), so we resolve --resume here
            // (CLI-specific) before handing off.
            let resolved_thread_id = thread_id
                .clone()
                .or_else(|| std::env::var("DISTRI_THREAD_ID").ok())
                .or_else(|| resume.as_ref().map(|r| resolve_resume_arg(r)));

            // Parse --context env vars if provided
            let env_vars = context.and_then(|ctx_json| {
                let ctx: RunContext = serde_json::from_str(&ctx_json).unwrap_or_else(|e| {
                    eprintln!("Warning: failed to parse --context: {}", e);
                    RunContext::default()
                });
                let mut all_vars = std::collections::HashMap::<String, String>::new();
                all_vars.extend(ctx.envs);
                all_vars.extend(ctx.env_vars);
                all_vars.extend(ctx.secrets);
                if all_vars.is_empty() {
                    None
                } else {
                    Some(all_vars)
                }
            });

            let run_opts = RunOptions {
                agent,
                task,
                task_id,
                thread_id: resolved_thread_id,
                model: override_model,
                env_vars,
                skip_connections_context: false,
                tags: if tag_map.is_empty() {
                    None
                } else {
                    Some(tag_map)
                },
                trace_context: None,
            };
            // Attach any --header values to the client config so every request
            // (build_run_params + the streaming call) carries them.
            if !header_map.is_empty() {
                config.headers = Some(header_map);
            }
            let agent_name = resolve_agent_name(&run_opts);

            // Verify the agent exists before registering anything. Only existence
            // matters here, so the cheap card fetch is enough.
            // `name@N` runs saved version N: the card is the pinned one.
            if app.fetch_agent_card(&agent_name).await?.is_none() {
                return Err(anyhow::anyhow!(
                    "{} on {}",
                    distri_cli::tasks_cli::not_found_message(&agent_name),
                    base_url
                ));
            }
            // The server names the bare agent on its events, so local tools
            // are keyed by the bare name (`name@N` → `name`).
            let tool_agent = distri_shared::AgentRef::parse(&agent_name)
                .map(|r| r.name)
                .unwrap_or_else(|_| agent_name.clone());
            // Register local CLI tool handlers + ship their schemas to the
            // server. The CLI is always the execution environment for any
            // external tool calls the server delegates back — there is no
            // remote/sandbox mode where a container owns tool execution
            // instead.
            let permissions =
                PermissionEngine::load(&workspace, cli.config.as_deref(), cli.permission_mode)?;
            let mut tool_defs = register_all(
                &app.registry(),
                &tool_agent,
                &workspace,
                permissions,
                std::sync::Arc::new(distri_cli::interact::TerminalBroker),
            );
            // Script tools: `.distri/tools/*.ts` and `~/.distri/tools/*.ts`.
            tool_defs.extend(
                register_script_tools(
                    &app.registry(),
                    &workspace,
                    cli.config.clone(),
                    std::sync::Arc::new(distri_cli::interact::TerminalBroker),
                    distri_cli::local_events::LocalEvents::default(),
                )
                .await,
            );
            app.add_tool_definitions(tool_defs);

            // Build params via the shared entry point. We split build +
            // stream (vs. calling run_agent directly) so we can inject
            // external tool schemas in between.
            let distri_client = Distri::from_config(config.clone());
            let mut params = build_run_params(&distri_client, &run_opts).await;
            // inject_external_tools is a no-op when no schemas were added.
            if let Err(err) = app.inject_external_tools(&mut params) {
                return Err(anyhow::anyhow!("Tool registration error: {}", err));
            }

            println!("Streaming agent '{}' via {}", agent_name, base_url);
            let registry = app.registry();
            register_approval_handler(
                &registry,
                std::sync::Arc::new(distri_cli::interact::TerminalBroker),
            );
            let mut stream_config = config.clone().with_timeout(600);
            stream_config.traceparent = traceparent;
            let http_client = stream_config.build_http_client()?;
            let mut client = AgentStreamClient::from_config(config.clone())
                .with_http_client(http_client)
                .with_tool_registry(registry);
            for tool in extra_tools {
                client.register_dynamic_tool(tool);
            }
            // print_stream_verbose is a pretty-print wrapper over
            // AgentStreamClient::stream_agent — same underlying call that
            // distri::run::stream_run wraps, just with terminal rendering.
            print_stream_verbose(
                &client,
                &agent_name,
                params,
                cli.verbose,
                Some(agent_name.clone()),
                true,
            )
            .await?;
        }
        Commands::Sessions { thread, agent } => {
            if tui::available() {
                // The chat TUI with the run tree open: follow any run, answer
                // what it waits on with this machine's tools, then keep chatting.
                tui_chat::run_tui_chat(
                    &mut app,
                    &config,
                    tui_chat::TuiChatOptions {
                        agent: agent.unwrap_or_else(|| "distri".to_string()),
                        resume: None,
                        extra_tools: Vec::new(),
                        permission_mode: cli.permission_mode,
                        distri_toml: cli.config.clone(),
                        open_runs: true,
                        thread,
                    },
                )
                .await?;
            } else {
                tui::runs::print_plain(&client, thread).await?;
            }
        }
        Commands::Tasks(args) => {
            distri_cli::tasks_cli::run(args, &client).await?;
        }
        Commands::Agents { command } => match command.unwrap_or(AgentsCommands::List) {
            AgentsCommands::Card {
                agent,
                extended,
                json,
            } => {
                distri_cli::tasks_cli::print_card(&client, &agent, extended, json).await?;
            }
            AgentsCommands::Versions { agent, json } => {
                distri_cli::tasks_cli::print_versions(&client, &agent, json).await?;
            }
            AgentsCommands::List => {
                for agent in app.list_agents().await? {
                    println!("{} - {}", agent.get_name(), agent.get_description());
                }
            }
            AgentsCommands::Delete { agent, yes } => {
                if !yes {
                    eprint!("Delete agent '{}'? This cannot be undone. [y/N] ", agent);
                    let mut input = String::new();
                    std::io::stdin().read_line(&mut input).ok();
                    if !input.trim().eq_ignore_ascii_case("y") {
                        println!("Aborted.");
                        return Ok(());
                    }
                }
                match client.delete_agent(&agent).await {
                    Ok(()) => println!("Agent '{}' deleted successfully.", agent),
                    Err(err) => {
                        eprintln!("Failed to delete agent '{}': {}", agent, err);
                        std::process::exit(1);
                    }
                }
            }
            AgentsCommands::Push { path, all } => {
                if path.is_dir() && !all {
                    eprintln!(
                        "Path is a directory. Re-run with --all to push all agent files inside."
                    );
                    std::process::exit(1);
                }

                if path.is_file() {
                    push_file(&client, &path).await?;
                } else if path.is_dir() {
                    let mut entries = fs::read_dir(&path).await?;
                    let mut pushed = 0usize;
                    while let Some(entry) = entries.next_entry().await? {
                        let meta = entry.metadata().await?;
                        if !meta.is_file() {
                            continue;
                        }
                        let file_path = entry.path();
                        let is_pushable = file_path
                            .extension()
                            .and_then(|s| s.to_str())
                            .map(|ext| {
                                ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("json")
                            })
                            .unwrap_or(false);
                        if is_pushable {
                            push_file(&client, &file_path).await?;
                            pushed += 1;
                        }
                    }
                    if pushed == 0 {
                        eprintln!("No agent files (.md, .json) found in {}", path.display());
                    }
                    // Individual push_file calls already print success messages
                } else {
                    anyhow::bail!("Path {} does not exist", path.display());
                }
            }
        },
        Commands::Tools { command } => match command.unwrap_or(ToolsCommands::List {
            filter: None,
            agent: None,
        }) {
            ToolsCommands::List { filter, agent } => {
                let term = filter.map(|t| t.to_lowercase());
                let matches = |name: &str, description: &str| {
                    term.as_ref().is_none_or(|t| {
                        name.to_lowercase().contains(t) || description.to_lowercase().contains(t)
                    })
                };

                // Local script tools first: they need no server.
                let host = tools::script_tool_host(
                    &workspace,
                    cli.config.clone(),
                    std::sync::Arc::new(distri_cli::interact::TerminalBroker),
                )?;
                let discovery = host.discover(&tools::builtin_tool_names()).await;
                tools::print_discovery_problems(&discovery);
                let scripts: Vec<_> = discovery
                    .tools
                    .iter()
                    .filter(|t| matches(t.name(), &t.export.description))
                    .collect();
                if !scripts.is_empty() {
                    println!("Script tools:");
                    for t in scripts {
                        println!(
                            "  {} - {} [{}: {}]",
                            t.name(),
                            t.export.description,
                            t.scope,
                            t.path.display()
                        );
                    }
                    println!();
                }

                if let Some(agent_id) = agent {
                    app.fetch_agent_card(&agent_id).await?;
                }
                let mut tools = app.list_tools().await?;
                tools.retain(|t| matches(&t.tool_name, &t.description));
                for tool in tools {
                    println!("{} - {}", tool.tool_name, tool.description);
                }
            }
            ToolsCommands::New { name, user } => {
                let host = tools::script_tool_host(
                    &workspace,
                    cli.config.clone(),
                    std::sync::Arc::new(distri_cli::interact::TerminalBroker),
                )?;
                let dir = if user {
                    host.config()
                        .user_tools_dir
                        .clone()
                        .ok_or_else(|| anyhow::anyhow!("no user tools directory"))?
                } else {
                    host.config().project_tools_dir()
                };
                let path = distri_cli::script_tools::scaffold(&dir, &name)?;
                println!("Created {}", path.display());
                println!(
                    "Try it: distri tools test {} '{{\"input\": \"hello\"}}'",
                    name
                );
            }
            ToolsCommands::Test { name, input } => {
                let input: serde_json::Value = match input {
                    Some(raw) => serde_json::from_str(&raw)
                        .with_context(|| format!("input is not JSON: {raw}"))?,
                    None => serde_json::Value::Object(Default::default()),
                };
                let host = tools::script_tool_host(
                    &workspace,
                    cli.config.clone(),
                    std::sync::Arc::new(distri_cli::interact::TerminalBroker),
                )?;
                let discovery = host.discover(&tools::builtin_tool_names()).await;
                tools::print_discovery_problems(&discovery);
                let Some(tool) = discovery.find(&name) else {
                    anyhow::bail!(
                        "no script tool '{}' in {} or ~/.distri/tools",
                        name,
                        host.config().project_tools_dir().display()
                    );
                };
                // The input is checked against the schema first; progress and log lines are
                // printed as they arrive.
                match host
                    .call(tool, &input, Some(tools::print_script_events()))
                    .await
                {
                    Ok(out) => {
                        println!("{}", serde_json::to_string_pretty(&out.value)?);
                    }
                    Err(e) => {
                        eprintln!("{}", e);
                        std::process::exit(1);
                    }
                }
            }
            ToolsCommands::Check { name } => {
                let host = tools::script_tool_host(
                    &workspace,
                    cli.config.clone(),
                    std::sync::Arc::new(distri_cli::interact::TerminalBroker),
                )?;
                if !tools::check_script_tools(&host, name.as_deref()).await {
                    std::process::exit(1);
                }
            }
            ToolsCommands::Invoke {
                name,
                input,
                session,
            } => {
                let payload = match input {
                    Some(raw) => {
                        serde_json::from_str(&raw).unwrap_or(serde_json::Value::String(raw))
                    }
                    None => serde_json::json!({}),
                };
                let result = app.call_tool(&name, payload, session).await?;
                println!("{}", serde_json::to_string_pretty(&result)?);
            }
        },
        Commands::Profile { command } => {
            handle_profile_command(command)?;
        }
        Commands::Login {
            email,
            skip_workspace,
            profile,
        } => {
            login::handle_login_command(email, skip_workspace, profile).await?;
        }
        Commands::Prompts { command } => {
            let command = command.unwrap_or(PromptsCommands::List);
            handle_prompts_command(&client, command).await?;
        }
        Commands::Skills { command } => {
            let command = command.unwrap_or(SkillsCommands::List { all: false });
            handle_skills_command(&client, command).await?;
        }
        Commands::Apply {
            target,
            set,
            dry_run,
            json,
            wait,
            test,
            list,
            export,
        } => {
            apply::handle_apply(
                &client,
                apply::ApplyArgs {
                    target,
                    set,
                    dry_run,
                    json,
                    wait,
                    test,
                    list,
                    export,
                },
            )
            .await?;
        }
        Commands::Push { path, dry_run } => {
            push::handle_push(&client, path, dry_run).await?;
        }
        Commands::Checkout { out, scope, force } => {
            push::handle_checkout(&client, out, scope, force).await?;
        }
        Commands::Search { query, registry } => {
            push::handle_search(query, registry).await?;
        }
        Commands::Install { reference } => {
            push::handle_install(&client, &reference).await?;
        }
        Commands::Registry { command } => {
            push::handle_registry(command)?;
        }
        Commands::Connections { command } => {
            let command = command.unwrap_or(ConnectionsCommands::List);
            handle_connections_command(&client, command).await?;
        }
        Commands::Secrets { command } => {
            let command = command.unwrap_or(SecretsCommands::List);
            handle_secrets_command(&client, command).await?;
        }
        Commands::Providers { command } => {
            let command = command.unwrap_or(ProvidersCommands::List);
            handle_providers_command(&client, command).await?;
        }
        Commands::Models { command } => {
            let command = command.unwrap_or(ModelsCommands::List);
            handle_models_command(&client, command).await?;
        }
        Commands::Threads { command } => {
            let command = command.unwrap_or(ThreadsCommands::List);
            threads::handle_threads_command(&client, command).await?;
        }
        Commands::Traces { command } => {
            let command = command.unwrap_or(TracesCommands::List {
                limit: 20,
                agent: None,
                tags: vec![],
            });
            traces::handle_traces_command(&client, command).await?;
        }
        Commands::Integrate { command } => {
            integrate::handle(&client, command).await?;
        }
        Commands::Optimize { command } => {
            traces::handle_optimize_command(&client, command).await?;
        }
        Commands::Update { pre } => {
            commands::update::run(pre).await?;
        }
        Commands::Version => {
            commands::version::run()?;
        }
        Commands::Uninstall => {
            commands::uninstall::run()?;
        }
        Commands::Serve { .. } => unreachable!("serve handled earlier"),
    }

    Ok(())
}

fn parse_cli_with_default_serve() -> Cli {
    Cli::parse()
}

async fn run_distri_server(
    cli: &Cli,
    host: Option<String>,
    port: u16,
    headless: bool,
    no_ui: bool,
    server_version: Option<String>,
    ui_version: Option<String>,
    no_browser: bool,
) -> Result<()> {
    // Resolve the server binary via the launcher (downloads if needed).
    let server_opts = launcher::resolve::ResolveOpts {
        pinned_version: server_version
            .as_deref()
            .map(semver::Version::parse)
            .transpose()
            .context("invalid --server-version")?,
        allow_pre: false,
        force_refresh: false,
    };
    let http = reqwest::Client::new();
    eprintln!("Resolving distri-server binary...");
    let server_bin = launcher::resolve::resolve_server(&http, &server_opts)
        .await
        .context("resolving distri-server")?;
    eprintln!("Using distri-server: {}", server_bin.display());

    // Optionally resolve the UI bundle.
    let ui_path = if no_ui {
        None
    } else {
        let ui_opts = launcher::resolve::ResolveOpts {
            pinned_version: ui_version
                .as_deref()
                .map(semver::Version::parse)
                .transpose()
                .context("invalid --ui-version")?,
            allow_pre: false,
            force_refresh: false,
        };
        eprintln!("Resolving UI bundle...");
        match launcher::resolve::resolve_ui(&http, &ui_opts).await {
            Ok(p) => {
                eprintln!("Using UI bundle: {}", p.display());
                Some(p)
            }
            Err(e) => {
                eprintln!("Warning: could not resolve UI bundle ({e}); continuing without UI");
                None
            }
        }
    };

    let mut cmd = Command::new(&server_bin);

    if cli.verbose {
        cmd.arg("--verbose");
    }
    if let Some(host) = host {
        cmd.arg("--host").arg(host);
    }
    cmd.arg("--port").arg(port.to_string());
    if headless {
        cmd.arg("--headless");
    }
    if let Some(ref p) = ui_path {
        cmd.arg("--ui-dist").arg(p);
    }

    // Open browser before blocking on the child process.
    if !no_browser && !headless {
        let url = format!("http://localhost:{}/ui/", port);
        eprintln!("Opening browser at {url}");
        let _ = open::that(&url);
    }

    eprintln!("Starting distri-server: {}", server_bin.display());
    let status = cmd.status().with_context(|| "starting distri-server")?;
    if !status.success() {
        anyhow::bail!("distri-server exited with {}", status);
    }

    Ok(())
}

/// Parse the `--overrides` JSON into a `DefinitionOverrides`.
/// Expected format: `{"model": "...", "dynamic_tools": [{"name": "...", ...}]}`
///
/// Every field the caller sets has to be carried through to the request.
/// Returning only `dynamic_tools` here silently dropped `--overrides
/// '{"model":"…"}'`: the server honours `definition_overrides.model`
/// (`AgentDefinition::apply_overrides`) and `RunOptions.model` feeds it, but
/// the value never left the CLI, so the run went to the workspace default and
/// said nothing.
/// Parse repeated `key=value` CLI args into a map. Accepts `key=value`
/// (value may contain `=`). Pairs without `=` or with an empty key are skipped
/// with a warning.
fn parse_key_value_pairs(pairs: &[String]) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for raw in pairs {
        match raw.split_once('=') {
            Some((k, v)) if !k.trim().is_empty() => {
                map.insert(k.trim().to_string(), v.to_string());
            }
            _ => eprintln!("Warning: ignoring malformed key=value pair: '{raw}'"),
        }
    }
    map
}

fn parse_cli_overrides(json: Option<&str>) -> distri_shared::configuration::DefinitionOverrides {
    let Some(json) = json else {
        return Default::default();
    };
    match serde_json::from_str::<distri_shared::configuration::DefinitionOverrides>(json) {
        Ok(overrides) => overrides,
        Err(e) => {
            eprintln!("Warning: failed to parse --overrides: {e}");
            Default::default()
        }
    }
}
