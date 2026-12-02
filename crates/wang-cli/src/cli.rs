//! The command line: every `wang` subcommand and its options (clap).

use crate::prelude::*;

#[derive(Parser)]
#[command(
    name = "wang",
    version,
    about = "Secure, lightweight, token-cheap laptop agent",
    after_help = "Just say what you want:  wang \"clean up my Downloads folder\"  (quote it if it starts with a command name)"
)]
pub(crate) struct Cli {
    /// Config file (default: ~/.config/wang/config.toml)
    #[arg(long, global = true)]
    pub(crate) config: Option<PathBuf>,
    /// No command: first-run setup if needed, then chat (starting the daemon if it isn't running)
    #[command(subcommand)]
    pub(crate) cmd: Option<Cmd>,
}

#[derive(Subcommand)]
pub(crate) enum Cmd {
    /// Guided setup: API key, phone (Telegram, QR pairing), always-on, logins (asks before each change)
    Setup {
        /// Only this part: phone | awake | logins | screen
        #[arg(value_enum)]
        step: Option<setup::Step>,
    },
    /// Anything that isn't a command is a task: `wang fix the typo in notes.txt`
    #[command(external_subcommand)]
    Task(Vec<String>),
    /// What works on this machine and how to fix what doesn't (changes nothing)
    Doctor,
    /// Create ~/.config/wang/config.toml and ~/.config/wang/.env
    Init,
    /// Run the daemon in the foreground (what the systemd service runs)
    Run,
    /// Talk to the daemon. With a message: one-shot. Without: interactive.
    Chat {
        /// Message to send (one-shot mode)
        message: Vec<String>,
        /// Conversation to use; the daemon keeps history per session while it runs
        #[arg(long, short, default_value = "cli")]
        session: String,
        /// Start a fresh conversation first
        #[arg(long)]
        new: bool,
    },
    /// Tokens and $ spent
    Cost {
        #[arg(value_enum, default_value = "today")]
        period: Period,
    },
    /// Agent health: success rate, cost per success, failing tools
    Stats {
        #[arg(value_enum, default_value = "week")]
        period: StatsPeriod,
    },
    /// Push notifications (ntfy)
    Notify {
        #[command(subcommand)]
        action: NotifyAction,
    },
    /// Step-by-step timeline of a task (default: the latest)
    Trace { task: Option<i64> },
    /// Rate a task 👍 / 👎 (default: the latest)
    Rate {
        #[arg(value_enum)]
        verdict: Verdict,
        task: Option<i64>,
    },
    /// Run the eval suite (default: replay recorded model calls, $0)
    Eval {
        /// Call the real model and (re)record cassettes
        #[arg(long)]
        live: bool,
        /// Route later steps to [routing] cheap_model (compare with a run without it)
        #[arg(long)]
        routing: bool,
        /// Run only this task id
        #[arg(long)]
        only: Option<String>,
        /// Harness arms to compare: wang (as shipped), plain (no harness optimizations), plan (forced orchestration)
        #[arg(long, value_delimiter = ',', default_value = "wang")]
        arms: Vec<wang_evals::Arm>,
        /// Runs per task and arm (live models vary run to run)
        #[arg(long, default_value_t = 1)]
        trials: u32,
        /// Live: stop starting runs once this many USD are spent
        #[arg(long)]
        max_usd: Option<f64>,
        /// Print a saved run's report (a folder under evals/runs) instead of running
        #[arg(long)]
        show: Option<PathBuf>,
        /// Suite folder (default ./evals)
        #[arg(long, default_value = "evals")]
        dir: PathBuf,
    },
    /// Scale bench: N agents at once against a fake model server ($0), ramped until something gives
    Bench {
        /// Concurrency levels to ramp through
        #[arg(long, value_delimiter = ',', default_value = "1,10,50,100,250,500,1000")]
        levels: Vec<usize>,
        /// Tasks each agent runs in a row per level
        #[arg(long, default_value_t = 2)]
        tasks: usize,
        /// Fake model delay before each reply (ms)
        #[arg(long, default_value_t = 100)]
        latency_ms: u64,
        /// Stop before system free memory drops below this (MB)
        #[arg(long, default_value_t = 1024)]
        min_free_mb: u64,
        /// Run tools without the sandbox (to measure what the sandbox costs at scale)
        #[arg(long)]
        no_sandbox: bool,
        /// Output folder (default ./bench/runs/<time>)
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Token proxy for other agents (Claude Code, opencode): savings + cost ledger. `wang proxy stats` for results
    Proxy(wang_proxy::Cli),
    /// Open pages in the sandboxed browser and print what the agent sees (the compact view)
    Browse {
        /// URLs to open, in order
        #[arg(required = true)]
        urls: Vec<String>,
        /// Which part of a long page to print
        #[arg(long, default_value_t = 1)]
        part: usize,
        /// Print a size/time/memory table instead of the pages
        #[arg(long)]
        stats: bool,
    },
    /// Sign in to your sites in a visible window, once; wang's browser stays signed in after that: `wang login youtube.com instagram.com`
    Login {
        /// Sites to open for signing in (you can open more in the window)
        sites: Vec<String>,
    },
    /// Tasks wang does on a schedule: `wang schedule add "every weekday at 8am" summarize hacker news`
    Schedule {
        #[command(subcommand)]
        action: ScheduleAction,
    },
    /// Serve wang's tools to Claude Code / Claude Desktop (MCP over stdio): `claude mcp add wang -- wang mcp`
    Mcp {
        /// add / list / rm / test plugged-in MCP servers (none: serve wang's tools over stdio)
        #[command(subcommand)]
        action: Option<crate::mcp_cmd::McpAction>,
        /// Forward tools to the running daemon (how a subscription brain gets its hands)
        #[arg(long)]
        via_daemon: bool,
        /// Session the calls belong to (with --via-daemon)
        #[arg(long, default_value = "mcp")]
        session: String,
        /// Daemon socket (with --via-daemon; default: $WANG_SOCKET or the usual one)
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// wang's skills (how-tos in ~/.config/wang/skills): list, show, add, rm
    Skill {
        #[command(subcommand)]
        action: SkillAction,
    },
    /// Small local model (llama.cpp, in the jail) for history summaries at $0
    Local {
        #[command(subcommand)]
        action: LocalAction,
    },
    /// Firecracker micro-VMs: setup, run a command, try approaches in parallel, bench
    Vm {
        #[command(subcommand)]
        action: VmAction,
    },
    /// Approve a pending privileged action
    Approve { id: String },
    /// Deny a pending privileged action
    Deny { id: String },
    /// Long-term memory: list, add, remove or search facts
    Memory {
        #[command(subcommand)]
        action: Option<MemoryAction>,
    },
    /// Manage the systemd user service
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Talk to wang with your voice: push-to-talk (Enter) or hands-free (`--wake`). Audio stays on the laptop.
    Voice {
        /// Download whisper.cpp + Piper (~350 MB) or test audio output
        #[command(subcommand)]
        action: Option<VoiceAction>,
        /// Hands-free: listen for the assistant's name before each command
        #[arg(long)]
        wake: bool,
        /// Conversation to use
        #[arg(long, short, default_value = "voice")]
        session: String,
        /// Start a fresh conversation first
        #[arg(long)]
        new: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum VoiceAction {
    /// Download speech-to-text (whisper.cpp) and text-to-speech (Piper), ~350 MB, checksums pinned
    Setup,
    /// Speak a sentence through Piper (checks audio out)
    Say {
        text: Vec<String>,
    },
}

#[derive(Subcommand)]
pub(crate) enum ScheduleAction {
    /// Add one: WHEN in plain English ("every day at 8:00", "every 2 hours", "in 20 minutes"), then the task
    Add {
        when: String,
        #[arg(required = true)]
        task: Vec<String>,
    },
    /// Scheduled tasks, next run and last result
    List,
    /// Run a scheduled task immediately (daemon must be running)
    Run { id: i64 },
    /// Stop one
    Rm { id: i64 },
}

#[derive(Subcommand)]
pub(crate) enum SkillAction {
    /// All skills, with when each is used
    List,
    /// Print one skill's instructions
    Show { name: String },
    /// Install a skill from a folder or SKILL.md file (shows it and asks first)
    Add { path: PathBuf },
    /// Delete a skill
    Rm { name: String },
}

#[derive(Subcommand)]
pub(crate) enum LocalAction {
    /// Download llama.cpp's server and the model (checksums pinned)
    Setup,
    /// Ask the local model something
    Ask { prompt: Vec<String> },
    /// Start time, speed, memory, and summary quality on a sample conversation
    Bench,
}

#[derive(Subcommand)]
pub(crate) enum VmAction {
    /// Download Firecracker + kernel, build the image from a Docker image, save a base snapshot
    Setup {
        /// Docker image for the VM's filesystem
        #[arg(long, default_value = wang_vm::setup::DEFAULT_IMAGE)]
        image: String,
        /// Rebuild the image and base snapshot
        #[arg(long)]
        rebuild: bool,
    },
    /// Run one command in a fresh VM and throw the VM away
    Run {
        command: Vec<String>,
        /// Cold boot instead of restoring the base snapshot
        #[arg(long)]
        boot: bool,
    },
    /// Fork the VM once per approach, run each, score each, keep the best
    Try {
        /// Run first, once; the approaches start from its result
        #[arg(long)]
        setup: Option<String>,
        /// Run after each approach in its VM; last output line = score (number), else exit 0 = pass
        #[arg(long)]
        score: Option<String>,
        /// The approaches (one shell command each)
        #[arg(required = true)]
        approaches: Vec<String>,
    },
    /// Measure boot, snapshot, restore, fork and memory sharing
    Bench {
        /// VMs to fork at once
        #[arg(long, default_value_t = 8)]
        clones: usize,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum Period {
    Today,
    Week,
    Month,
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum StatsPeriod {
    Today,
    Week,
    Month,
    All,
}

#[derive(Subcommand)]
pub(crate) enum NotifyAction {
    /// Show configured notifiers (no network call)
    Status,
    /// Send a test notification to the configured ntfy topic
    Test,
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum Verdict {
    Good,
    Bad,
}

#[derive(Subcommand)]
pub(crate) enum MemoryAction {
    /// List all saved facts
    List,
    /// Save a new fact
    Add {
        #[arg(required = true)]
        fact: Vec<String>,
    },
    /// Remove the nth fact (1-based, see `wang memory list`)
    Rm { n: usize },
    /// Search saved facts
    Search {
        #[arg(required = true)]
        query: Vec<String>,
    },
}

#[derive(Subcommand)]
pub(crate) enum ServiceAction {
    /// Write ~/.config/systemd/user/wang.service (doesn't start it)
    Install,
    /// Start the systemd user service
    Start,
    /// Stop the systemd user service
    Stop,
    /// Show whether the service is running (+ PID) or stopped
    Status,
    /// Stop, disable and remove ~/.config/systemd/user/wang.service
    Uninstall,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_parses_subcommands() {
        Cli::command().debug_assert();
        assert!(matches!(Cli::try_parse_from(["wang", "service", "start"]).unwrap().cmd, Some(Cmd::Service { action: ServiceAction::Start })));
        assert!(matches!(Cli::try_parse_from(["wang", "service", "stop"]).unwrap().cmd, Some(Cmd::Service { action: ServiceAction::Stop })));
        assert!(matches!(Cli::try_parse_from(["wang", "service", "status"]).unwrap().cmd, Some(Cmd::Service { action: ServiceAction::Status })));
        assert!(matches!(Cli::try_parse_from(["wang", "service", "uninstall"]).unwrap().cmd, Some(Cmd::Service { action: ServiceAction::Uninstall })));
        assert!(matches!(Cli::try_parse_from(["wang", "memory"]).unwrap().cmd, Some(Cmd::Memory { action: None })));
        assert!(matches!(Cli::try_parse_from(["wang", "memory", "list"]).unwrap().cmd, Some(Cmd::Memory { action: Some(MemoryAction::List) })));
        assert!(matches!(Cli::try_parse_from(["wang", "memory", "add", "test fact"]).unwrap().cmd, Some(Cmd::Memory { action: Some(MemoryAction::Add { .. }) })));
        assert!(matches!(Cli::try_parse_from(["wang", "memory", "rm", "1"]).unwrap().cmd, Some(Cmd::Memory { action: Some(MemoryAction::Rm { n: 1 }) })));
        assert!(matches!(Cli::try_parse_from(["wang", "memory", "search", "test"]).unwrap().cmd, Some(Cmd::Memory { action: Some(MemoryAction::Search { .. }) })));
        assert!(matches!(Cli::try_parse_from(["wang", "schedule", "run", "2"]).unwrap().cmd, Some(Cmd::Schedule { action: ScheduleAction::Run { id: 2 } })));
        assert!(matches!(Cli::try_parse_from(["wang", "notify", "status"]).unwrap().cmd, Some(Cmd::Notify { action: NotifyAction::Status })));
    }
}
