//! The agent's tools, one file each:
//!
//! | tool | file | runs where |
//! |---|---|---|
//! | `shell` | `shell.rs` | wang-jail (namespaces, cgroups, seccomp, egress allow-list) |
//! | `read_file`, `remember`, `recall` | `files.rs` | the jail / memory file |
//! | `web_fetch` | `web.rs` | in-process, domain allow-list, no private addresses |
//! | `browser` | `browser.rs` | headless Chrome in its own jail, one per conversation |
//! | `desktop` | `desktop.rs` | the user's apps, through accessibility |
//! | `vm` | `vm.rs` | throwaway Firecracker micro-VMs |
//! | `schedule`, `skill` | `schedule.rs`, `skill.rs` | wang's own stores |
//! | `<server>__<tool>` | `crate::mcp_client` | plugged-in MCP servers |
//!
//! This file holds what they share: the [`ToolCtx`] they run with, the fixed tool list
//! (stable order, so the cached prompt prefix never changes), dispatch, and the approval rules
//! ([`ToolCtx::approval_reason`]). If the sandbox is enabled but unavailable, sandboxed tools
//! fail closed.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};
use wang_jail::policy::{domain_allowed, is_hidden, is_private_ip, private_allowed};
use wang_jail::{Io, Jail, Policy};

mod web;
mod files;
mod shell;
mod browser;
mod desktop;
mod vm;
mod schedule;
mod skill;
#[cfg(test)]
mod tests;

use browser::*;
use desktop::*;
use files::*;
use schedule::*;
use shell::*;
use skill::*;
use vm::*;
use web::*;
pub use shell::run_shell;
pub use web::html_to_text;

/// How shell and read_file run. One per daemon, so the variants' sizes don't matter.
#[allow(clippy::large_enum_variant)]
pub enum Sandbox {
    Jailed { jail: Arc<Jail>, policy: Policy },
    /// Explicitly disabled in config.
    Off,
    /// Enabled but not working on this machine: sandboxed tools refuse to run.
    Unavailable(String),
}

#[derive(Debug, Clone)]
pub struct WebPolicy {
    pub domains: Vec<String>,
    pub allow_private: bool,
}

impl Default for WebPolicy {
    fn default() -> Self {
        Self { domains: vec!["*".into()], allow_private: false }
    }
}

#[derive(Clone)]
pub struct ToolCtx {
    pub workdir: PathBuf,
    pub http: reqwest::Client,
    pub sandbox: Arc<Sandbox>,
    pub web: Arc<WebPolicy>,
    pub memory: Option<Arc<crate::memory::Memory>>,
    pub browser: Option<Arc<wang_browser::Pool>>,
    pub vm: Option<Arc<wang_vm::Sessions>>,
    pub schedules: Option<Arc<crate::schedule::Store>>,
    pub skills: Option<Arc<crate::skills::Skills>>,
    pub desktop: Option<Arc<wang_desktop::Desktop>>,
    pub watches: Option<Arc<crate::watch::Store>>,
    pub calendar: Option<Arc<crate::watch::ics::Source>>,
    /// Plugged-in MCP servers.
    pub mcp: Option<Arc<crate::mcp_client::McpClients>>,
}

impl ToolCtx {
    pub fn new(workdir: PathBuf) -> Self {
        Self::with(workdir, Sandbox::Off, WebPolicy::default())
    }

    pub fn with(workdir: PathBuf, sandbox: Sandbox, web: WebPolicy) -> Self {
        let web = Arc::new(web);
        let w = web.clone();
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent("wang-agent/0.1")
            // Every redirect hop is held to the same policy.
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() >= 10 {
                    return attempt.error("too many redirects");
                }
                match check_url_static(&w, attempt.url()) {
                    Ok(()) => attempt.follow(),
                    Err(e) => attempt.error(format!("redirect blocked: {e}")),
                }
            }))
            .build()
            .expect("http client");
        Self { workdir, http, sandbox: Arc::new(sandbox), web, memory: None, browser: None, vm: None, schedules: None, skills: None, desktop: None, watches: None, calendar: None, mcp: None }
    }

    pub fn with_mcp(mut self, m: Option<Arc<crate::mcp_client::McpClients>>) -> Self {
        self.mcp = m;
        self
    }

    pub fn with_watches(mut self, w: Option<Arc<crate::watch::Store>>) -> Self {
        self.watches = w;
        self
    }

    pub fn with_calendar(mut self, c: Option<Arc<crate::watch::ics::Source>>) -> Self {
        self.calendar = c;
        self
    }

    pub fn with_desktop(mut self, d: Option<Arc<wang_desktop::Desktop>>) -> Self {
        self.desktop = d;
        self
    }

    pub fn with_skills(mut self, s: Option<Arc<crate::skills::Skills>>) -> Self {
        self.skills = s;
        self
    }

    pub fn with_schedules(mut self, s: Option<Arc<crate::schedule::Store>>) -> Self {
        self.schedules = s;
        self
    }

    pub fn with_vm(mut self, vm: Option<Arc<wang_vm::Sessions>>) -> Self {
        self.vm = vm;
        self
    }

    pub fn with_browser(mut self, pool: Option<Arc<wang_browser::Pool>>) -> Self {
        self.browser = pool;
        self
    }

    pub fn with_memory(mut self, m: Option<Arc<crate::memory::Memory>>) -> Self {
        self.memory = m;
        self
    }

    /// Why this call needs the user's approval (shown in the prompt), or None. Covers
    /// [`Self::needs_approval`] and the browser's signed-in-site guardrail.
    pub async fn approval_reason(&self, name: &str, input: &Value, session: &str) -> Option<String> {
        if self.needs_approval(name, input) {
            return Some(detail(name, input));
        }
        // A new skill changes how wang behaves from now on: the user reads it first.
        if name == "skill" && input.get("action").and_then(Value::as_str) == Some("save") {
            let n = input.get("name").and_then(Value::as_str).unwrap_or("?");
            let d = input.get("description").and_then(Value::as_str).unwrap_or("");
            let b: String = input.get("instructions").and_then(Value::as_str).unwrap_or("").chars().take(1500).collect();
            return Some(format!("save the skill \"{n}\" ({d}):\n{b}"));
        }
        if name == "desktop" {
            return self.desktop_reason(input).await;
        }
        if let Some(m) = &self.mcp
            && m.find(name).is_some()
        {
            return m.approval_reason(name, input);
        }
        if name != "browser" {
            return None;
        }
        let pool = self.browser.as_ref()?;
        let action = input.get("action").and_then(Value::as_str)?;
        // Uploading sends the user's file out: always asks, on any site.
        if action == "upload" {
            let p = input.get("path").and_then(Value::as_str).unwrap_or("");
            let shown = match upload_path(self, p) {
                Ok(real) => format!("{} ({})", real.display(), human_size(std::fs::metadata(&real).map(|m| m.len()).unwrap_or(0))),
                // Refused anyway when it runs; nothing to approve.
                Err(_) => return None,
            };
            let site = pool.page_host(session).await.unwrap_or_else(|| "the open page".into());
            return Some(format!("uploading {shown} to {site}"));
        }
        let n = input.get("ref").and_then(Value::as_u64).map(|n| n as usize);
        let submit = input.get("submit").and_then(Value::as_bool).unwrap_or(false);
        let url = input.get("url").and_then(Value::as_str);
        pool.guard(session, action, n, submit, if action == "open" { url } else { None }).await
    }

    /// Does this call need the user's approval? Privileged shell commands do when they
    /// actually gain something (write paths or network), and every shell command does
    /// when the sandbox is off.
    pub fn needs_approval(&self, name: &str, input: &Value) -> bool {
        if name != "shell" {
            return false;
        }
        match self.sandbox.as_ref() {
            Sandbox::Off => true,
            Sandbox::Unavailable(_) => false,
            Sandbox::Jailed { policy, .. } => {
                input.get("privileged").and_then(Value::as_bool) == Some(true)
                    && (!policy.write.is_empty() || !policy.domains.is_empty())
            }
        }
    }
}

/// What the sandbox did during one tool call (for traces).
#[derive(Debug, Clone, Default)]
pub struct SandboxInfo {
    pub setup_ms: Option<f64>,
    pub wall_ms: f64,
    pub peak_memory_bytes: Option<u64>,
    pub cpu_ms: Option<f64>,
    pub oom_killed: bool,
    pub pids_limit_hits: u64,
    pub timed_out: bool,
    pub blocked: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub text: String,
    pub is_error: bool,
    pub sandbox: Option<Box<SandboxInfo>>,
    /// A JPEG (base64) for the model to look at, e.g. a screenshot.
    pub image: Option<String>,
}

impl ToolOutput {
    fn ok(text: impl Into<String>) -> Self {
        Self { text: text.into(), is_error: false, sandbox: None, image: None }
    }
    fn err(text: impl Into<String>) -> Self {
        Self { text: text.into(), is_error: true, sandbox: None, image: None }
    }
}

/// The tools this context offers, in a fixed order so the cached prefix never changes.
pub fn definitions_for(ctx: &ToolCtx) -> Vec<Value> {
    let mut d = definitions();
    if let Some(pool) = &ctx.browser {
        d.push(browser_definition(pool.cfg.logins.as_ref()));
    }
    if ctx.vm.is_some() {
        d.push(vm_definition());
    }
    if ctx.schedules.is_some() {
        d.push(schedule_definition());
    }
    if ctx.skills.is_some() {
        d.push(skill_definition());
    }
    if ctx.desktop.is_some() {
        d.push(desktop_definition());
    }
    if ctx.watches.is_some() && ctx.browser.is_some() {
        d.push(crate::watch::tool_definition());
    }
    if let Some(m) = &ctx.mcp {
        d.extend(m.definitions());
    }
    d
}

/// Tool definitions, in a fixed order so the cached prefix never changes.
pub fn definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "read_file",
            "description": "Read a UTF-8 text file from the local machine. Relative paths resolve against the working directory; ~ expands to the home directory. Use offset/limit (1-based line numbers) to page through large files instead of reading them whole. Runs in a sandbox: some paths (keys, credentials, browser profiles) are hidden.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path"},
                    "offset": {"type": "integer", "description": "First line to return (1-based). Default 1."},
                    "limit": {"type": "integer", "description": "Max lines to return. Default: whole file."}
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": "shell",
            "description": "Run a bash command on the local machine in the working directory and return exit code, stdout and stderr. No stdin; interactive programs will not work. Prefer targeted commands (grep, head, tail, wc, find with filters) over commands that print huge outputs. Long outputs are truncated to their beginning and end. Runs in a sandbox: only some paths are visible or writable, network access is limited to an allow-list, and memory, CPU and process count are capped; the output says when the sandbox blocked something.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "The bash command to run"},
                    "timeout_secs": {"type": "integer", "description": "Kill the command after this many seconds. Default 60, max 300."},
                    "privileged": {"type": "boolean", "description": "Default false: the command runs read-only with no network. Set true only when it must change files in the user's writable folders or use the network allow-list; the user is asked to approve first."}
                },
                "required": ["command"]
            }
        }),
        json!({
            "name": "remember",
            "description": "Save a lasting fact about the user or their setup to long-term memory (preferences, names, recurring details). One short fact per call. Don't save secrets or one-off details.",
            "input_schema": {
                "type": "object",
                "properties": {"fact": {"type": "string", "description": "The fact, as a short standalone sentence"}},
                "required": ["fact"]
            }
        }),
        json!({
            "name": "recall",
            "description": "Search long-term memory for facts saved earlier. Relevant facts are often attached to the user's message already; use this to look for something specific.",
            "input_schema": {
                "type": "object",
                "properties": {"query": {"type": "string", "description": "Keywords to search for"}},
                "required": ["query"]
            }
        }),
        json!({
            "name": "web_fetch",
            "description": "Fetch a URL over HTTP(S) with GET and return its text. HTML is converted to plain text; JSON and other text types are returned as-is. Binary content is rejected.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "http:// or https:// URL"}
                },
                "required": ["url"]
            }
        }),
    ]
}

pub async fn run(name: &str, input: &Value, ctx: &ToolCtx) -> ToolOutput {
    run_in(name, input, ctx, "default").await
}

async fn calendar_tool(ctx: &ToolCtx) -> ToolOutput {
    let Some(src) = &ctx.calendar else {
        return ToolOutput::err(
            "no calendar link set (CALENDAR_ICS_URL in ~/.config/wang/.env); \
             read https://calendar.google.com/calendar/r/agenda in the browser instead",
        );
    };
    let now = chrono::Local::now();
    let to = now + chrono::Duration::hours(36);
    let events = match src.events(now, to).await {
        Ok(e) => e,
        Err(e) => return ToolOutput::err(format!("{e:#}")),
    };
    if events.is_empty() {
        return ToolOutput::ok("No events in the next 36 hours.".to_string());
    }
    let today = now.date_naive();
    let mut today_lines = Vec::new();
    let mut tomorrow_lines = Vec::new();
    for ev in &events {
        if ev.start.date_naive() == today {
            today_lines.push(ev.text());
        } else {
            tomorrow_lines.push(ev.text());
        }
    }
    let mut out = String::new();
    if !today_lines.is_empty() {
        out.push_str("Today:\n");
        for l in today_lines { out.push_str(&format!("  {l}\n")); }
    }
    if !tomorrow_lines.is_empty() {
        out.push_str("Tomorrow:\n");
        for l in tomorrow_lines { out.push_str(&format!("  {l}\n")); }
    }
    ToolOutput::ok(out.trim_end().to_string())
}

/// `session`: the conversation, so stateful tools (the browser) keep one instance per conversation.
pub async fn run_in(name: &str, input: &Value, ctx: &ToolCtx, session: &str) -> ToolOutput {
    match name {
        "browser" => browser(input, ctx, session).await,
        "vm" => vm_tool(input, ctx, session).await,
        "schedule" => schedule_tool(input, ctx, session),
        "skill" => skill_tool(input, ctx),
        "desktop" => desktop_tool(input, ctx).await,
        "watch" if input.get("action").and_then(Value::as_str) == Some("calendar") => {
            calendar_tool(ctx).await
        }
        "watch" => match &ctx.watches {
            Some(store) => match crate::watch::tool(store, input, session) {
                Ok(t) => ToolOutput::ok(t),
                Err(e) => ToolOutput::err(format!("{e:#}")),
            },
            None => ToolOutput::err("watches are off ([proactive] enabled = false)"),
        },
        "read_file" => read_file(input, ctx).await,
        "shell" => shell(input, ctx).await,
        "web_fetch" => web_fetch(input, ctx).await,
        "remember" | "recall" => memory_tool(name, input, ctx),
        other => match &ctx.mcp {
            Some(m) if m.find(other).is_some() => match m.call(other, input).await {
                Ok((text, is_error, image)) => ToolOutput { text, is_error, sandbox: None, image },
                Err(e) => ToolOutput::err(format!("{other}: {e:#}")),
            },
            _ => ToolOutput::err(format!("unknown tool: {other}")),
        },
    }
}

/// One-line summary of a tool call for traces and the chat stream.
pub fn detail(name: &str, input: &Value) -> String {
    let key = match name {
        "shell" => "command",
        "read_file" => "path",
        "web_fetch" => "url",
        "remember" => "fact",
        "recall" => "query",
        "desktop" => {
            let action = input.get("action").and_then(Value::as_str).unwrap_or("?");
            let arg = ["target", "ref", "keys", "text", "window", "query"]
                .iter()
                .find_map(|k| input.get(*k).map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string())))
                .unwrap_or_default();
            return format!("{action} {arg}").trim().chars().take(160).collect();
        }
        "skill" => {
            let action = input.get("action").and_then(Value::as_str).unwrap_or("?");
            let name = input.get("name").and_then(Value::as_str).unwrap_or("");
            return format!("{action} {name}").trim().to_string();
        }
        "schedule" => {
            let action = input.get("action").and_then(Value::as_str).unwrap_or("?");
            let when = input.get("when").and_then(Value::as_str).unwrap_or("");
            let task = input.get("task").and_then(Value::as_str).unwrap_or("");
            return format!("{action} {when} {task}").split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect();
        }
        "vm" => {
            let action = input.get("action").and_then(Value::as_str).unwrap_or("?");
            let arg = input
                .get("command")
                .and_then(Value::as_str)
                .map(String::from)
                .or_else(|| input.get("commands").and_then(Value::as_array).map(|c| format!("{} alternatives", c.len())))
                .unwrap_or_default();
            let s = format!("{action} {arg}").trim().replace('\n', " ⏎ ");
            return s.chars().take(160).collect();
        }
        "browser" => {
            let action = input.get("action").and_then(Value::as_str).unwrap_or("?");
            let arg = input
                .get("url")
                .and_then(Value::as_str)
                .map(String::from)
                .or_else(|| input.get("ref").and_then(Value::as_u64).map(|r| format!("[{r}]")))
                .unwrap_or_default();
            let text = input.get("text").and_then(Value::as_str).map(|t| format!(" \"{t}\"")).unwrap_or_default();
            return format!("{action} {arg}{text}").trim().chars().take(160).collect();
        }
        // A plugged-in MCP tool (`server__tool`): "server tool: first argument".
        n if n.contains("__") => {
            let (server, tool) = n.split_once("__").unwrap_or((n, ""));
            let arg = input.as_object().and_then(|o| o.values().next()).map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string())).unwrap_or_default();
            return format!("{server} {tool}: {arg}").trim_end_matches([':', ' ']).chars().take(160).collect();
        }
        _ => "",
    };
    let s = input.get(key).and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| input.to_string());
    let s = s.replace('\n', " ⏎ ");
    if s.chars().count() > 160 { format!("{}…", s.chars().take(160).collect::<String>()) } else { s }
}

fn cap_middle_str(s: &str, n: usize) -> String {
    wang_tokens::cap_middle(s, n).text
}

fn human_size(n: u64) -> String {
    if n >= 1 << 20 { format!("{:.1} MB", n as f64 / (1 << 20) as f64) } else { format!("{} KB", n.div_ceil(1024)) }
}

fn str_arg<'a>(input: &'a Value, key: &str) -> Result<&'a str, ToolOutput> {
    input
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ToolOutput::err(format!("missing or non-string argument '{key}'")))
}

fn int_arg(input: &Value, key: &str) -> Option<u64> {
    input.get(key).and_then(Value::as_u64)
}

fn resolve(ctx: &ToolCtx, p: &str) -> PathBuf {
    let p = crate::config::expand_tilde(p);
    let p = if p.is_absolute() { p } else { ctx.workdir.join(p) };
    // Normalize `..` without touching the filesystem, so policy checks see the real target.
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

fn unavailable(reason: &str) -> ToolOutput {
    ToolOutput::err(format!(
        "sandbox unavailable, so this tool is disabled: {reason}\nFix the sandbox (run `jail check`), or set [sandbox] enabled = false in the wang config to run tools unsandboxed (not recommended)."
    ))
}
