//! Agent loop: model -> tools -> results -> repeat. Every call is metered (ledger) and
//! traced (spans), and progress is streamed to the channel as `ServerMsg` events.
//!
//! History is append-only (thinking / reasoning blocks are passed back untouched), which keeps
//! the prompt-cache prefix stable. The only removal is rolling back a *trailing* turn that
//! can't be continued (refusal / truncated tool call).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use serde_json::{Value, json};
use crate::workflow::{self, Workflow};
use wang_tokens::{CallRecord, Ledger, ToolRecord, Usage, cap_middle, ledger::fmt_tokens};
use wang_trace::{Kind, Status, Tracer};

use crate::approvals::{Approvals, Decision};
use crate::model::{CallCtx, ModelClient};
use crate::notify::{Notice, Notify};
use crate::protocol::ServerMsg;
use crate::tools::{self, ToolCtx};

mod prompt;
pub use prompt::{DEFAULT_SPOKEN_STYLE, Persona, SYSTEM_RULES, system_prompt};

pub struct Conversation {
    pub id: String,
    pub messages: Vec<Value>,
    /// Prompt size of the latest model call (drives history compaction).
    pub last_prompt_tokens: u64,
    /// The brain CLI's own session id (Claude Code / Codex), resumed on the next message.
    pub cli_session: Option<String>,
}

impl Conversation {
    pub fn new(id: impl Into<String>) -> Self {
        Self { id: id.into(), messages: Vec::new(), last_prompt_tokens: 0, cli_session: None }
    }

    /// Append user text. If the history already ends with a user message (e.g. tool
    /// results after a step limit), merge into it so roles keep alternating.
    pub fn push_user_text(&mut self, text: &str) {
        let block = json!({"type": "text", "text": text});
        if let Some(last) = self.messages.last_mut()
            && last["role"] == "user"
                && let Some(arr) = last["content"].as_array_mut() {
                    arr.push(block);
                    return;
                }
        self.messages.push(json!({"role": "user", "content": [block]}));
    }
}

pub struct TurnResult {
    pub reply: String,
    pub usage: Usage,
    pub cost_usd: f64,
    pub calls: u32,
    pub task_id: i64,
    pub outcome: String,
    pub workflow: Workflow,
    /// Replaces the token/$ part of the footer (e.g. "via your Claude subscription").
    pub note: Option<String>,
}

impl TurnResult {
    pub fn footer(&self) -> String {
        if let Some(n) = &self.note {
            return format!("— task #{} · {} tool call{} · {n}", self.task_id, self.calls, if self.calls == 1 { "" } else { "s" });
        }
        format!(
            "— task #{} · {} · {} call{} · {} in ({:.0}% cached) · {} out · ${:.4}",
            self.task_id,
            self.workflow.name(),
            self.calls,
            if self.calls == 1 { "" } else { "s" },
            fmt_tokens(self.usage.prompt_tokens()),
            self.usage.cache_hit_ratio() * 100.0,
            fmt_tokens(self.usage.output_tokens),
            self.cost_usd
        )
    }
}

pub type Events<'a> = &'a (dyn Fn(ServerMsg) + Send + Sync);

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Max model calls per task.
    pub max_steps: u32,
    /// Tool outputs longer than this (chars) keep head + tail.
    pub tool_output_cap: usize,
    /// Same call (tool + input) failing this many times aborts the task.
    pub loop_fail_limit: u32,
    /// Same call made this many times aborts the task, even if it succeeds.
    pub loop_repeat_limit: u32,
    /// Max spend per task in USD; 0 = no budget.
    pub budget_usd: f64,
    /// Summarize older history once a prompt exceeds this many tokens (0 = never).
    pub compact_at_tokens: u64,
    /// User turns kept verbatim after compaction.
    pub compact_keep_turns: usize,
    /// Replace a repeated call's byte-identical output with a pointer to the earlier one.
    /// Off only for the eval baseline ("plain" arm).
    pub dedupe: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_steps: 20,
            tool_output_cap: 12_000,
            loop_fail_limit: 3,
            loop_repeat_limit: 5,
            budget_usd: 0.0,
            compact_at_tokens: 0,
            compact_keep_turns: 2,
            dedupe: true,
        }
    }
}

pub const COMPACT_SYSTEM: &str = "You summarize a conversation between a user and their laptop assistant, for the assistant's own later use. \
Keep: the user's goals and preferences, decisions made, facts learned (names, paths, numbers, versions), what was done, \
and anything still pending. Drop: pleasantries, raw tool output, failed attempts that taught nothing. \
Write plain text, under 300 words.";

pub struct Agent<C> {
    pub client: C,
    pub ledger: Arc<Ledger>,
    pub tracer: Arc<Tracer>,
    pub ctx: ToolCtx,
    pub limits: Limits,
    pub notifier: Option<Arc<dyn Notify>>,
    pub approvals: Option<Arc<Approvals>>,
    /// Local model for history summaries ($0); the main model is the fallback.
    pub summarizer: Option<Arc<crate::model::local::LocalModel>>,
    /// Multi-agent orchestration settings (M11).
    pub orchestration: crate::orchestrate::OrchestrationCfg,
    tools: Vec<Value>,
    /// System prompt (from the persona), fixed for the agent's lifetime.
    pub(crate) system: String,
    pub persona: Persona,
    /// Thinking on the user's own subscription (Claude Code / Codex) instead of `client`.
    /// Switchable while running (Telegram `/brain`).
    pub brain: std::sync::RwLock<Option<Arc<crate::brain::CliBrain>>>,
    /// Where conversations are saved after every turn (None = memory only).
    pub sessions_db: Option<Arc<crate::sessions::SessionStore>>,
    /// Brain turns in progress, by session: where their tool calls report.
    pub(crate) cli_turns: std::sync::Mutex<HashMap<String, crate::brain::CliTurn>>,
}

/// How often one exact call (tool + input) has been made / has failed in this task.
#[derive(Default)]
struct CallCount {
    name: String,
    detail: String,
    calls: u32,
    fails: u32,
    last_error: String,
    /// Hash of the latest output and the call that produced it (for dedupe).
    last_output: Option<(u64, String)>,
}

pub(crate) struct ToolOutcome {
    pub(crate) block: Value,
    pub(crate) is_error: bool,
    error: String,
    output_hash: u64,
    id: String,
}

/// The image format from base64's first bytes (MCP servers may send PNG/GIF/WebP).
fn image_type(b64: &str) -> &'static str {
    if b64.starts_with("iVBOR") {
        "image/png"
    } else if b64.starts_with("R0lG") {
        "image/gif"
    } else if b64.starts_with("UklGR") {
        "image/webp"
    } else {
        "image/jpeg"
    }
}

fn has_image(block: &Value) -> bool {
    block["content"].as_array().is_some_and(|c| c.iter().any(|p| p["type"] == "image"))
}

/// Replace images in earlier tool results with a short note.
pub(crate) fn drop_old_images(messages: &mut [Value]) {
    for m in messages.iter_mut().filter(|m| m["role"] == "user") {
        for b in m["content"].as_array_mut().into_iter().flatten() {
            if let Some(parts) = b["content"].as_array_mut() {
                for p in parts.iter_mut().filter(|p| p["type"] == "image") {
                    *p = json!({"type": "text", "text": "[older screenshot removed; take a new one if you need to see the screen]"});
                }
            }
        }
    }
}

fn hash_text(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

pub(crate) fn text_of(content: &[Value]) -> String {
    content
        .iter()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

impl<C: ModelClient> Agent<C> {
    pub fn new(client: C, ledger: Arc<Ledger>, tracer: Arc<Tracer>, ctx: ToolCtx, limits: Limits) -> Self {
        let tools = tools::definitions_for(&ctx);
        let persona = Persona::default();
        let system = system_prompt(&persona);
        Self { client, ledger, tracer, ctx, limits, notifier: None, approvals: None, summarizer: None, orchestration: Default::default(), tools, system, persona, brain: Default::default(), sessions_db: None, cli_turns: Default::default() }
    }

    pub fn with_sessions(mut self, s: Option<Arc<crate::sessions::SessionStore>>) -> Self {
        self.sessions_db = s;
        self
    }

    pub fn with_brain(self, b: Option<Arc<crate::brain::CliBrain>>) -> Self {
        *self.brain.write().unwrap() = b;
        self
    }

    pub fn current_brain(&self) -> Option<Arc<crate::brain::CliBrain>> {
        self.brain.read().unwrap().clone()
    }

    /// Is there an API model to fall back on (or to use when no brain CLI is set)?
    pub fn has_api_model(&self) -> bool {
        self.client.provider() != "none"
    }

    pub fn with_persona(mut self, p: Persona) -> Self {
        self.system = system_prompt(&p);
        self.persona = p;
        self
    }

    pub fn with_orchestration(mut self, o: crate::orchestrate::OrchestrationCfg) -> Self {
        self.orchestration = o;
        self
    }

    pub fn with_summarizer(mut self, s: Option<Arc<crate::model::local::LocalModel>>) -> Self {
        self.summarizer = s;
        self
    }

    pub fn with_notifier(mut self, n: Option<Arc<dyn Notify>>) -> Self {
        self.notifier = n;
        self
    }

    pub fn with_approvals(mut self, a: Option<Arc<Approvals>>) -> Self {
        self.approvals = a;
        self
    }

    /// Replace older history with a model-written summary, keeping the last few user turns
    /// verbatim. Cuts only at a user message that starts a turn (never between a tool call
    /// and its result). Returns (messages summarized, cost).
    async fn compact(&self, conv: &mut Conversation, task_id: i64, root: Option<i64>, events: Events<'_>) -> Result<Option<(usize, f64)>> {
        let starts: Vec<usize> = conv
            .messages
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                m["role"] == "user"
                    && m["content"].as_array().is_some_and(|c| c.iter().all(|b| b["type"] == "text"))
            })
            .map(|(i, _)| i)
            .collect();
        let keep = self.limits.compact_keep_turns.max(1);
        if starts.len() <= keep {
            return Ok(None);
        }
        let cut = starts[starts.len() - keep];
        if cut == 0 {
            return Ok(None);
        }
        let mut transcript = String::new();
        for m in &conv.messages[..cut] {
            let role = m["role"].as_str().unwrap_or("?");
            for b in m["content"].as_array().into_iter().flatten() {
                match b["type"].as_str() {
                    Some("text") => transcript += &format!("{role}: {}\n", b["text"].as_str().unwrap_or("")),
                    Some("tool_use") => transcript += &format!("assistant ran {}: {}\n", b["name"].as_str().unwrap_or("?"), tools::detail(b["name"].as_str().unwrap_or(""), &b["input"])),
                    Some("tool_result") => {
                        let c: String = match &b["content"] {
                            Value::String(s) => s.clone(),
                            v => v.to_string(),
                        };
                        transcript += &format!("tool result: {}\n", c.chars().take(400).collect::<String>().replace('\n', " "));
                    }
                    _ => {}
                }
            }
        }
        events(ServerMsg::ToolStart { name: "compact".into(), detail: format!("summarizing {cut} earlier messages") });
        let span = self.span(task_id, root, Kind::ModelCall, "compact history", json!({"gen_ai.operation.name": "chat", "wang.compact.messages": cut}));
        let started = Instant::now();
        let noop = |_: &str| {};
        let ctx = CallCtx { session: &conv.id, on_text: &noop, step: 0 };
        let msgs = vec![json!({"role": "user", "content": [{"type": "text", "text": format!("Conversation so far:\n\n{transcript}")}]})];
        // A local model summarizes for $0 when one is configured and the transcript fits.
        let mut local_summary = None;
        if let Some(local) = &self.summarizer {
            if transcript.len() <= local.fits_chars(500) {
                match local.chat(crate::model::local::LOCAL_COMPACT_SYSTEM, &format!("Conversation:\n\n{transcript}"), 500).await {
                    Ok(r) if !r.text.is_empty() => local_summary = Some(r),
                    Ok(_) => tracing::warn!("local model gave an empty summary; using the main model"),
                    Err(e) => tracing::warn!("local model failed ({e:#}); using the main model"),
                }
            } else {
                tracing::info!("history too long for the local model's context; using the main model");
            }
        }
        let (summary, model, usage, cost) = if let Some(r) = local_summary {
            let name = self.summarizer.as_ref().map(|s| s.name.clone()).unwrap_or_else(|| "local".into());
            let usage = Usage { input_tokens: r.prompt_tokens, output_tokens: r.output_tokens, ..Default::default() };
            let c = self.ledger.record_call(
                task_id,
                &CallRecord {
                    model: &name,
                    usage,
                    provider_cost: Some(0.0),
                    latency_ms: r.ms,
                    ttft_ms: None,
                    stop_reason: "compact",
                },
            )?;
            (r.text, name, usage, c)
        } else {
            let resp = match self.client.create(COMPACT_SYSTEM, &[], &msgs, &ctx).await {
                Ok(r) => r,
                Err(e) => {
                    self.end(span, Status::Error, json!({"error.message": format!("{e:#}")}));
                    tracing::warn!("history compaction failed, keeping full history: {e:#}");
                    return Ok(None);
                }
            };
            let c = self.ledger.record_call(
                task_id,
                &CallRecord {
                    model: &resp.model,
                    usage: resp.usage,
                    provider_cost: resp.cost_usd,
                    latency_ms: started.elapsed().as_millis() as u64,
                    ttft_ms: resp.ttft_ms,
                    stop_reason: "compact",
                },
            )?;
            (text_of(&resp.content), resp.model.clone(), resp.usage, c)
        };
        let c = cost;
        self.end(
            span,
            Status::Ok,
            json!({"gen_ai.response.model": model, "gen_ai.usage.input_tokens": usage.prompt_tokens(),
                   "gen_ai.usage.output_tokens": usage.output_tokens, "wang.cost_usd": c,
                   "wang.compact.tokens_before": conv.last_prompt_tokens}),
        );
        let mut kept: Vec<Value> = conv.messages.split_off(cut);
        if let Some(arr) = kept[0]["content"].as_array_mut() {
            arr.insert(0, json!({"type": "text", "text": format!("[Summary of our earlier conversation, written by wang to save tokens]\n{summary}")}));
        }
        conv.messages = kept;
        conv.last_prompt_tokens = 0;
        events(ServerMsg::ToolEnd { name: "compact".into(), ok: true, ms: started.elapsed().as_millis() as u64, trimmed: false, repeated: false });
        Ok(Some((cut, c)))
    }

    /// Fire-and-forget push; a failed alert must never fail the task.
    async fn notify(&self, n: Notice) {
        if let Some(notifier) = &self.notifier {
            match tokio::time::timeout(std::time::Duration::from_secs(10), notifier.send(&n)).await {
                Ok(Ok(())) => tracing::info!("sent alert: {}", n.title),
                Ok(Err(e)) => tracing::warn!("alert failed: {e:#}"),
                Err(_) => tracing::warn!("alert timed out"),
            }
        }
    }

    // Tracing must never break a task: failures are logged and ignored.
    pub(crate) fn span(&self, task: i64, parent: Option<i64>, kind: Kind, name: &str, attrs: Value) -> Option<i64> {
        self.tracer.start(task, parent, kind, name, attrs).map_err(|e| tracing::warn!("trace: {e:#}")).ok()
    }
    pub(crate) fn end(&self, span: Option<i64>, status: Status, attrs: Value) {
        if let Some(s) = span
            && let Err(e) = self.tracer.end(s, status, attrs) {
                tracing::warn!("trace: {e:#}");
            }
    }

    /// Handle one user message: multi-part tasks go to the orchestrator (planner + worker agents),
    /// everything else to the single agent loop with the matching workflow.
    pub async fn run_turn(&self, conv: &mut Conversation, source: &str, text: &str, events: Events<'_>) -> Result<TurnResult> {
        let r = self.run_turn_unsaved(conv, source, text, events).await;
        // Saved either way, so a restart picks up where this left off.
        if let Some(db) = &self.sessions_db
            && let Err(e) = db.save(conv)
        {
            tracing::warn!("saving conversation {}: {e:#}", conv.id);
        }
        r
    }

    async fn run_turn_unsaved(&self, conv: &mut Conversation, source: &str, text: &str, events: Events<'_>) -> Result<TurnResult> {
        if let Some(b) = self.current_brain() {
            match self.run_cli_turn(&b, conv, source, text, events).await {
                // The subscription ran out: finish on the API model if there is one.
                Err(e) if self.has_api_model() && crate::brain::is_limit(&format!("{e:#}")) => {
                    events(ServerMsg::Text { delta: format!("({e:#} Using {} / {} instead.)\n\n", self.client.provider(), self.client.model()) });
                }
                r => return r,
            }
        }
        // Pick the workflow (or honor a /research /code /quick /general /plan prefix).
        let (wf, body) = workflow::classify(text);
        if wf == Workflow::Plan {
            if self.orchestration.enabled {
                return self.orchestrate(conv, source, &body, events).await;
            }
            return self.run_loop(conv, source, Workflow::General, &body, events).await;
        }
        self.run_loop(conv, source, wf, &body, events).await
    }

    /// The user's message plus what rides with it: relevant saved facts (not in the system
    /// prompt, so the cached prefix stays identical), workflow guidance, spoken-reply style.
    pub(crate) fn decorate(&self, text: &str, source: &str, wf: Workflow) -> String {
        let mut user_text = text.to_string();
        if let Some(mem) = &self.ctx.memory {
            let hits: Vec<String> = mem.search(text, 3).into_iter().map(|(_, f)| f).collect();
            if !hits.is_empty() {
                user_text += "\n\n[From your saved memory; may be relevant]\n";
                user_text += &hits.iter().map(|f| format!("- {f}")).collect::<Vec<_>>().join("\n");
            }
        }
        if let Some(sk) = &self.ctx.skills {
            let idx = sk.index(1500);
            if !idx.is_empty() {
                user_text += "\n\n[Your skills: load one with the skill tool if it fits this request]\n";
                user_text += idx.trim_end();
            }
        }
        let guidance = wf.guidance(self.ctx.vm.is_some());
        if !guidance.is_empty() {
            user_text += &format!("\n\n[wang workflow: {}] {guidance}", wf.name());
        }
        if let Some(g) = self.persona.reply_guidance(source) {
            user_text += &format!("\n\n[spoken reply] {g}");
        }
        user_text
    }

    /// The single agent loop: model → tools → results → repeat, under one workflow.
    pub async fn run_loop(&self, conv: &mut Conversation, source: &str, wf: Workflow, text: &str, events: Events<'_>) -> Result<TurnResult> {
        let vm = self.ctx.vm.is_some();
        let allowed = wf.allowed(vm);
        let max_steps = wf.max_steps(self.limits.max_steps);
        let task_id = self.ledger.start_task(source, text)?;
        let goal: String = text.chars().take(500).collect();
        let root = self.span(
            task_id,
            None,
            Kind::Task,
            "task",
            json!({"wang.goal": goal, "wang.source": source, "wang.session": conv.id, "wang.workflow": wf.name(),
                   "gen_ai.provider.name": self.client.provider(), "gen_ai.request.model": self.client.model()}),
        );
        let mut cost = 0.0;
        if self.limits.compact_at_tokens > 0 && conv.last_prompt_tokens > self.limits.compact_at_tokens
            && let Some((n, c)) = self.compact(conv, task_id, root, events).await? {
                tracing::info!(task_id, messages = n, "compacted history");
                cost += c;
            }
        let rollback_len = conv.messages.len();
        let user_text = self.decorate(text, source, wf);
        if let Some(r) = root
            && user_text.contains("[From your saved memory")
        {
            let _ = self.tracer.annotate(r, json!({"wang.memory.recalled": true}));
        }
        conv.push_user_text(&user_text);

        let mut usage = Usage::default();
        let mut calls = 0u32;
        let mut counts: HashMap<String, CallCount> = HashMap::new();
        let on_text = |t: &str| events(ServerMsg::Text { delta: t.to_string() });

        let outcome: Result<(String, &str)> = async {
            loop {
                if self.limits.budget_usd > 0.0 && cost >= self.limits.budget_usd {
                    let msg = format!(
                        "I paused this task: it has used ${cost:.4} of its ${:.2} budget. Reply \"continue\" to give it another ${:.2}.",
                        self.limits.budget_usd, self.limits.budget_usd
                    );
                    let goal_short: String = text.chars().take(120).collect();
                    self.notify(Notice {
                        title: format!("wang: task #{task_id} paused (budget)"),
                        message: format!("{goal_short}\n\nSpent ${cost:.4} of ${:.2}. Reply \"continue\" in wang chat to keep going.", self.limits.budget_usd),
                        priority: 3,
                        tags: vec!["moneybag".into()],
                        approval_id: None,
                    })
                    .await;
                    return Ok((msg, "budget_paused"));
                }
                if calls >= max_steps {
                    return Ok((
                        format!("I stopped after {max_steps} model calls (step limit). Reply \"continue\" to keep going."),
                        "step_limit",
                    ));
                }
                let step = self.span(task_id, root, Kind::Step, &format!("step {}", calls + 1), json!({}));
                let mc = self.span(
                    task_id,
                    step,
                    Kind::ModelCall,
                    &format!("chat {}", self.client.model()),
                    json!({"gen_ai.operation.name": "chat", "gen_ai.provider.name": self.client.provider(),
                           "gen_ai.request.model": self.client.model(), "wang.history_messages": conv.messages.len()}),
                );
                let started = Instant::now();
                let ctx = CallCtx { session: &conv.id, on_text: &on_text, step: calls + 1 };
                let resp = match self.client.create(&self.system, &self.tools, &conv.messages, &ctx).await {
                    Ok(r) => r,
                    Err(e) => {
                        let msg = format!("{e:#}");
                        self.end(mc, Status::Error, json!({"error.type": "model_error", "error.message": msg}));
                        self.end(step, Status::Error, json!({}));
                        return Err(e);
                    }
                };
                let latency_ms = started.elapsed().as_millis() as u64;
                calls += 1;
                conv.last_prompt_tokens = resp.usage.prompt_tokens();
                let c = self.ledger.record_call(
                    task_id,
                    &CallRecord {
                        model: &resp.model,
                        usage: resp.usage,
                        provider_cost: resp.cost_usd,
                        latency_ms,
                        ttft_ms: resp.ttft_ms,
                        stop_reason: &resp.stop_reason,
                    },
                )?;
                usage.add(&resp.usage);
                cost += c;
                let u = &resp.usage;
                self.end(
                    mc,
                    Status::Ok,
                    json!({
                        "gen_ai.response.model": resp.model,
                        "gen_ai.response.finish_reasons": [resp.stop_reason],
                        "gen_ai.usage.input_tokens": u.prompt_tokens(),
                        "gen_ai.usage.output_tokens": u.output_tokens,
                        "gen_ai.usage.cache_read.input_tokens": u.cache_read_tokens,
                        "gen_ai.usage.cache_creation.input_tokens": u.cache_write_tokens,
                        "gen_ai.usage.reasoning_tokens": u.reasoning_tokens,
                        "wang.cost_usd": c,
                        "wang.ttft_ms": resp.ttft_ms,
                        "wang.request_bytes": resp.request_bytes,
                    }),
                );
                tracing::info!(task_id, step = calls, stop = %resp.stop_reason, prompt = u.prompt_tokens(),
                               cached = u.cache_read_tokens, out = u.output_tokens, "model call");

                match resp.stop_reason.as_str() {
                    "refusal" => {
                        self.end(step, Status::Error, json!({"error.message": "model declined"}));
                        conv.messages.truncate(rollback_len); // roll back the whole turn
                        return Ok(("The model declined this request.".to_string(), "refusal"));
                    }
                    "max_tokens" if resp.content.iter().any(|b| b["type"] == "tool_use") => {
                        self.end(step, Status::Error, json!({"error.message": "output limit hit inside a tool call"}));
                        return Ok((
                            "My reply hit the output limit in the middle of a tool call. Try a narrower request.".into(),
                            "max_tokens",
                        ));
                    }
                    _ => {}
                }

                let tool_uses: Vec<Value> = resp.content.iter().filter(|b| b["type"] == "tool_use").cloned().collect();
                let mut msg = json!({"role": "assistant", "content": resp.content});
                for (k, v) in resp.message_extra {
                    msg[k] = v;
                }
                conv.messages.push(msg);

                if resp.stop_reason != "tool_use" || tool_uses.is_empty() {
                    self.end(step, Status::Ok, json!({}));
                    let mut reply = text_of(conv.messages.last().unwrap()["content"].as_array().unwrap());
                    // The model's text was already streamed; stream only what wang adds.
                    let mut extra = String::new();
                    if resp.stop_reason == "max_tokens" {
                        extra = "\n[reply cut off at the output limit]".into();
                    } else if reply.is_empty() {
                        extra = "(no text reply)".into();
                    }
                    if !extra.is_empty() {
                        events(ServerMsg::Text { delta: extra.clone() });
                        reply += &extra;
                    }
                    return Ok((reply.trim().to_string(), "done"));
                }

                // Run all tool calls concurrently; return every result in ONE user message.
                let keys: Vec<String> = tool_uses.iter().map(|tu| format!("{}:{}", tu["name"], tu["input"])).collect();
                let prior: Vec<(bool, Option<(u64, String)>)> = tool_uses
                    .iter()
                    .zip(&keys)
                    .map(|(tu, k)| {
                        let c = counts.entry(k.clone()).or_default();
                        c.calls += 1;
                        c.name = tu["name"].as_str().unwrap_or_default().to_string();
                        c.detail = tools::detail(&c.name, &tu["input"]);
                        (c.calls > 1, if self.limits.dedupe { c.last_output.clone() } else { None })
                    })
                    .collect();
                let session = conv.id.clone();
                let outcomes = futures::future::join_all(
                    tool_uses
                        .iter()
                        .zip(prior)
                        .map(|(tu, (rep, prev))| self.exec_tool(&session, allowed, wf, task_id, step, tu, rep, prev, events)),
                )
                .await;
                for (k, o) in keys.iter().zip(&outcomes) {
                    let c = counts.get_mut(k).unwrap();
                    if o.is_error {
                        c.fails += 1;
                        c.last_error = o.error.clone();
                    }
                    c.last_output = Some((o.output_hash, o.id.clone()));
                }
                let results: Vec<Value> = outcomes.into_iter().map(|o| o.block).collect();
                // Only the newest screenshots stay in the history: each old one would be paid
                // for again on every call.
                if results.iter().any(has_image) {
                    drop_old_images(&mut conv.messages);
                }
                conv.messages.push(json!({"role": "user", "content": results}));

                // Loop detection: the same exact call failing (or just repeating) too often.
                let hit = counts
                    .values()
                    .find(|c| c.fails >= self.limits.loop_fail_limit)
                    .map(|c| (c, format!("failed {} times", c.fails)))
                    .or_else(|| {
                        counts
                            .values()
                            .find(|c| c.calls >= self.limits.loop_repeat_limit)
                            .map(|c| (c, format!("was made {} times", c.calls)))
                    });
                if let Some((c, why)) = hit {
                    let call = format!("{}: {}", c.name, c.detail);
                    self.end(step, Status::Error, json!({"wang.loop.call": call, "wang.loop.reason": why}));
                    let last_error: String = c.last_error.lines().take(3).collect::<Vec<_>>().join(" / ");
                    let mut reply = format!(
                        "I stopped this task: the same call ({call}) {why}, which looks like a loop."
                    );
                    if !last_error.is_empty() {
                        reply += &format!("\nLast error: {last_error}");
                    }
                    reply += "\nTell me how you'd like to proceed.";
                    let goal_short: String = text.chars().take(120).collect();
                    self.notify(Notice {
                        title: format!("wang: task #{task_id} stopped (loop)"),
                        message: format!("{goal_short}\n\n{call} {why}.{}", if last_error.is_empty() { String::new() } else { format!("\n{last_error}") }),
                        priority: 4,
                        tags: vec!["warning".into(), "repeat".into()],
                        approval_id: None,
                    })
                    .await;
                    return Ok((reply, "loop_aborted"));
                }
                self.end(step, Status::Ok, json!({}));
            }
        }
        .await;

        match outcome {
            Ok((reply, status)) => {
                if status != "done" {
                    // wang's own message (loop / step limit / refusal / truncation): stream it too.
                    events(ServerMsg::Text { delta: reply.clone() });
                }
                self.ledger.finish_task(task_id, calls, status)?;
                self.end(
                    root,
                    if status == "done" { Status::Ok } else { Status::Error },
                    json!({"wang.outcome": status, "wang.steps": calls, "wang.cost_usd": cost,
                           "gen_ai.usage.input_tokens": usage.prompt_tokens(), "gen_ai.usage.output_tokens": usage.output_tokens}),
                );
                Ok(TurnResult { reply, usage, cost_usd: cost, calls, task_id, outcome: status.to_string(), workflow: wf, note: None })
            }
            Err(e) => {
                let _ = self.ledger.finish_task(task_id, calls, "error");
                self.end(
                    root,
                    Status::Error,
                    json!({"wang.outcome": "error", "wang.steps": calls, "wang.cost_usd": cost, "error.message": format!("{e:#}")}),
                );
                Err(e)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn exec_tool(
        &self,
        session: &str,
        allowed: Option<&[&str]>,
        wf: Workflow,
        task_id: i64,
        step: Option<i64>,
        tu: &Value,
        repeated: bool,
        prev: Option<(u64, String)>,
        events: Events<'_>,
    ) -> ToolOutcome {
        let id = tu["id"].as_str().unwrap_or_default().to_string();
        let name = tu["name"].as_str().unwrap_or_default();
        let input = tu.get("input").cloned().unwrap_or(json!({}));
        let detail = tools::detail(name, &input);
        events(ServerMsg::ToolStart { name: name.to_string(), detail: detail.clone() });
        let span = self.span(
            task_id,
            step,
            Kind::ToolCall,
            &format!("execute_tool {name}"),
            json!({"gen_ai.operation.name": "execute_tool", "gen_ai.tool.name": name, "gen_ai.tool.call.id": id,
                   "wang.tool.detail": detail, "wang.tool.repeated": repeated}),
        );
        // Workflow gate: tools outside this kind of task are refused, with the right ones named.
        if let Some(ok) = allowed
            && !ok.contains(&name)
        {
            let why = format!(
                "The {} workflow doesn't use {name}. Use one of: {}. (The user can start the message with /general to allow every tool.)",
                wf.name(),
                ok.join(", ")
            );
            self.end(span, Status::Error, json!({"error.type": "workflow", "error.message": why}));
            events(ServerMsg::ToolEnd { name: name.to_string(), ok: false, ms: 0, trimmed: false, repeated });
            let _ = self.ledger.record_tool(task_id, &ToolRecord { name, detail: &detail, is_error: true, error: Some(&why), repeated, ..Default::default() });
            let block = json!({"type": "tool_result", "tool_use_id": id, "content": why, "is_error": true});
            return ToolOutcome { block, is_error: true, error: why, output_hash: 0, id };
        }
        // Approval gate: privileged shell commands, and browser actions that would act as the
        // user on a site where wang is signed in with their logins.
        let reason = self.ctx.approval_reason(name, &input, session).await;
        if let (Some(why), None, "browser") = (&reason, &self.approvals, name) {
            let why = format!("Not done: {why}, and there's no way to ask the user for approval here. Tell them what you wanted to do instead.");
            self.end(span, Status::Error, json!({"error.type": "guardrail", "error.message": why}));
            events(ServerMsg::ToolEnd { name: name.to_string(), ok: false, ms: 0, trimmed: false, repeated });
            let _ = self.ledger.record_tool(task_id, &ToolRecord { name, detail: &detail, is_error: true, error: Some(&why), repeated, ..Default::default() });
            let block = json!({"type": "tool_result", "tool_use_id": id, "content": why, "is_error": true});
            return ToolOutcome { block, is_error: true, error: why, output_hash: 0, id };
        }
        if let (Some(appr), Some(why)) = (&self.approvals, &reason) {
            let shown = if name == "browser" { format!("{detail} — {why}") } else { detail.clone() };
            let (aid, rx) = appr.open();
            events(ServerMsg::ApprovalRequest { id: aid.clone(), tool: name.to_string(), detail: shown.clone() });
            let aspan = self.span(task_id, span, Kind::Approval, "approval", json!({"wang.approval.id": aid, "gen_ai.tool.name": name}));
            appr.notify(&aid, task_id, &format!("{name}: {shown}")).await;
            let (decision, waited) = appr.wait(&aid, rx).await;
            self.end(
                aspan,
                if decision == Decision::Approved { Status::Ok } else { Status::Error },
                json!({"wang.approval.decision": decision.as_str(), "wang.approval.wait_ms": waited.as_millis() as u64}),
            );
            events(ServerMsg::ApprovalResult { id: aid, decision: decision.as_str().to_string() });
            if decision != Decision::Approved {
                let why = match decision {
                    Decision::TimedOut => format!("No approval within {} minutes, so it was not run.", appr.timeout.as_secs() / 60),
                    _ => "The user denied this action, so it was not run. Ask them how to proceed instead of retrying.".to_string(),
                };
                self.end(span, Status::Error, json!({"error.type": "approval_denied", "error.message": why}));
                events(ServerMsg::ToolEnd { name: name.to_string(), ok: false, ms: waited.as_millis() as u64, trimmed: false, repeated });
                let _ = self.ledger.record_tool(
                    task_id,
                    &ToolRecord { name, detail: &detail, is_error: true, error: Some(&why), repeated, ms: waited.as_millis() as u64, ..Default::default() },
                );
                let block = json!({"type": "tool_result", "tool_use_id": id, "content": why, "is_error": true});
                return ToolOutcome { block, is_error: true, error: why, output_hash: 0, id };
            }
        }
        let started = Instant::now();
        let out = tools::run_in(name, &input, &self.ctx, session).await;
        let ms = started.elapsed().as_millis() as u64;
        let output_hash = hash_text(&out.text);
        // Dedupe: an identical call that produced byte-identical output already sits in the
        // conversation, so point at it instead of paying for the same tokens again.
        let deduped = matches!(&prev, Some((h, _)) if *h == output_hash);
        let mut capped = cap_middle(&out.text, self.limits.tool_output_cap);
        if let (true, Some((_, prev_id))) = (deduped, &prev) {
            capped.text = format!("[output identical to the earlier identical call {prev_id}; not repeated to save tokens]");
            capped.sent_bytes = capped.text.len();
        }
        let error: String = if out.is_error { out.text.chars().take(300).collect() } else { String::new() };
        let _ = self.ledger.record_tool(
            task_id,
            &ToolRecord {
                name,
                detail: &detail,
                raw_bytes: capped.raw_bytes,
                sent_bytes: capped.sent_bytes,
                ms,
                is_error: out.is_error,
                error: out.is_error.then_some(error.as_str()),
                repeated,
            },
        );
        let mut attrs = json!({"wang.tool.raw_bytes": capped.raw_bytes, "wang.tool.sent_bytes": capped.sent_bytes,
                               "wang.tool.trimmed": capped.truncated() && !deduped, "wang.tool.deduped": deduped});
        if let Some(sb) = &out.sandbox {
            attrs["wang.sandbox.setup_ms"] = json!(sb.setup_ms);
            attrs["wang.sandbox.wall_ms"] = json!(sb.wall_ms);
            attrs["wang.sandbox.peak_memory_bytes"] = json!(sb.peak_memory_bytes);
            attrs["wang.sandbox.cpu_ms"] = json!(sb.cpu_ms);
            attrs["wang.sandbox.oom_killed"] = json!(sb.oom_killed);
            attrs["wang.sandbox.pids_limit_hits"] = json!(sb.pids_limit_hits);
            attrs["wang.sandbox.timed_out"] = json!(sb.timed_out);
            attrs["wang.sandbox.blocked"] = json!(sb.blocked);
        }
        if out.is_error {
            attrs["error.type"] = json!("tool_error");
            attrs["error.message"] = json!(error);
        }
        self.end(span, if out.is_error { Status::Error } else { Status::Ok }, attrs);
        events(ServerMsg::ToolEnd { name: name.to_string(), ok: !out.is_error, ms, trimmed: capped.truncated(), repeated });

        let mut block = match &out.image {
            Some(img) => json!({"type": "tool_result", "tool_use_id": id, "content": [
                {"type": "text", "text": capped.text},
                {"type": "image", "source": {"type": "base64", "media_type": image_type(img), "data": img}},
            ]}),
            None => json!({"type": "tool_result", "tool_use_id": id, "content": capped.text}),
        };
        if out.is_error {
            block["is_error"] = json!(true);
        }
        ToolOutcome { block, is_error: out.is_error, error, output_hash, id }
    }
}

#[cfg(test)]
pub(crate) mod tests;
