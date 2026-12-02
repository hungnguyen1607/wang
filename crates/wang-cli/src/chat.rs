//! Talking to the daemon: `wang` (chat), `wang <task>`, streamed replies and approvals in the terminal.

use crate::prelude::*;

/// Send one message and stream events until Done/Error. Returns the task id.
pub(crate) type StdinLines = tokio::io::Lines<tokio::io::BufReader<tokio::io::Stdin>>;

/// Bare `wang`: set up on first run, then chat with the daemon (started if needed).
pub(crate) async fn bare(cfg_path: &std::path::Path) -> Result<()> {
    config::load_env();
    if !setup::onboarded() {
        if !std::io::stdin().is_terminal() {
            println!("wang isn't set up yet: run `wang setup` (or `wang --help`).");
            return Ok(());
        }
        crate::setup::setup(cfg_path, None).await?;
        config::load_env();
        println!();
    }
    if !setup::api_key_set() {
        println!("wang's own agent needs an API key (put OPENROUTER_API_KEY=... in {}).", config::env_path().display());
        if setup::claude_has_wang() {
            println!("Or use wang from Claude Code: it's plugged in, just open `claude` and ask it to use wang.");
        } else {
            println!("Or use wang from Claude Code with your Claude login: `wang setup`.");
        }
        return Ok(());
    }
    setup::ensure_daemon().await?;
    chat(String::new(), "cli".into(), false).await
}

/// `wang <task>`: one-shot, starting the daemon if needed.
pub(crate) async fn task(cfg_path: &std::path::Path, text: String) -> Result<()> {
    config::load_env();
    if !setup::api_key_set() {
        bail!(
            "wang's own agent needs an API key: put OPENROUTER_API_KEY=... in {} (or use wang from Claude Code via `wang mcp`). Config: {}",
            config::env_path().display(),
            cfg_path.display()
        );
    }
    setup::ensure_daemon().await?;
    chat(text, "cli".into(), false).await
}

pub(crate) struct Printer {
    pub(crate) at_line_start: bool,
    pub(crate) color: bool,
}

impl Printer {
    fn dim(&self, s: &str) -> String {
        if self.color { format!("\x1b[2m{s}\x1b[0m") } else { s.to_string() }
    }
    pub(crate) fn text(&mut self, t: &str) {
        print!("{t}");
        let _ = std::io::stdout().flush();
        self.at_line_start = t.ends_with('\n');
    }
    pub(crate) fn newline(&mut self) {
        if !self.at_line_start {
            println!();
            self.at_line_start = true;
        }
    }
    pub(crate) fn side(&mut self, s: &str) {
        self.newline();
        eprintln!("{}", self.dim(s));
    }
}

/// Answer an approval over a separate connection (the main one is busy streaming).
pub(crate) async fn send_approval(id: &str, allow: bool) -> Result<()> {
    let mut c = Client::connect(&config::socket_path()).await?;
    c.send(&ClientMsg::Approve { id: id.into(), allow }).await?;
    match c.recv().await? {
        ServerMsg::Ok => Ok(()),
        ServerMsg::Error { message } => bail!(message),
        other => bail!("unexpected reply {other:?}"),
    }
}

/// Send one message and stream events until Done/Error. Returns the task id.
/// Approval requests are answered from the terminal (y/N) or from the phone, whichever comes first.
pub(crate) async fn run_message(c: &mut Client, p: &mut Printer, lines: &mut StdinLines, session: &str, text: &str, voice: bool, mut on_event: Option<&mut dyn FnMut(&ServerMsg)>) -> Result<Option<i64>> {
    c.send(&ClientMsg::Message { session: session.into(), text: text.into(), voice }).await?;
    let interactive = std::io::stdin().is_terminal();
    let mut pending: Option<String> = None;
    loop {
        let msg = tokio::select! {
            m = c.recv() => m?,
            line = lines.next_line(), if pending.is_some() && interactive => {
                let id = pending.take().unwrap();
                let allow = matches!(line?.as_deref().map(str::trim), Some("y" | "Y" | "yes"));
                if let Err(e) = send_approval(&id, allow).await {
                    eprintln!("{}", p.dim(&format!("  (couldn't answer: {e:#})")));
                }
                continue;
            }
        };
        if let Some(f) = on_event.as_mut() { f(&msg); }
        match msg {
            ServerMsg::Text { delta } => p.text(&delta),
            ServerMsg::ToolStart { name, detail } => p.side(&format!("  → {name}: {detail}")),
            ServerMsg::ToolEnd { name, ok, ms, trimmed, repeated } => {
                let mut s = format!("  {} {name} {:.2}s", if ok { "✓" } else { "✗" }, ms as f64 / 1e3);
                if trimmed {
                    s += " (output trimmed)";
                }
                if repeated {
                    s += " (repeat)";
                }
                p.side(&s);
            }
            ServerMsg::ApprovalRequest { id, tool, detail } => {
                p.newline();
                eprintln!("  ? wang wants to run a privileged {tool} command:\n      {detail}");
                if interactive {
                    eprint!("    approve? [y/N] (or answer on your phone) ");
                    let _ = std::io::stderr().flush();
                } else {
                    eprintln!("    waiting for approval: phone, or `wang approve {id}` / `wang deny {id}`");
                }
                pending = Some(id);
            }
            ServerMsg::ApprovalResult { decision, .. } => {
                if pending.take().is_some() {
                    eprintln!();
                }
                p.side(&format!("  {decision}"));
            }
            ServerMsg::Done { task_id, footer } => {
                p.newline();
                eprintln!("{}", p.dim(&footer));
                return Ok(Some(task_id));
            }
            ServerMsg::Error { message } => {
                p.newline();
                eprintln!("error: {message}");
                return Ok(None);
            }
            ServerMsg::Ok | ServerMsg::Tools { .. } | ServerMsg::ToolResult { .. } => {}
        }
    }
}

pub(crate) async fn chat(message: String, session: String, new: bool) -> Result<()> {
    let sock = config::socket_path();
    let mut c = Client::connect(&sock).await.map_err(|_| {
        anyhow::anyhow!(
            "the wang daemon isn't running (no socket at {}).\nStart it with `wang run`, or `systemctl --user start wang` if you installed the service.",
            sock.display()
        )
    })?;
    let mut p = Printer { at_line_start: true, color: std::io::stderr().is_terminal() };
    if new {
        c.send(&ClientMsg::New { session: session.clone() }).await?;
        c.recv().await?;
    }

    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    if !message.trim().is_empty() {
        run_message(&mut c, &mut p, &mut lines, &session, &message, false, None).await?;
        return Ok(());
    }

    eprintln!("{}", p.dim("wang chat — /new  /good  /bad  /trace  /cost  /memory  /quit · force a workflow: /research /code /quick /general /plan <message>"));
    let mut last_task: Option<i64> = None;
    loop {
        eprint!("> ");
        std::io::stderr().flush()?;
        let Some(line) = lines.next_line().await? else { break };
        let line = line.trim();
        match line {
            "" => continue,
            "/quit" | "/exit" => break,
            "/new" => {
                c.send(&ClientMsg::New { session: session.clone() }).await?;
                c.recv().await?;
                eprintln!("{}", p.dim("(new conversation)"));
            }
            "/good" | "/bad" => match init::rate(last_task, line == "/good") {
                Ok(id) => eprintln!("{}", p.dim(&format!("task #{id} rated {}", if line == "/good" { "👍" } else { "👎" }))),
                Err(e) => eprintln!("error: {e:#}"),
            },
            "/trace" => match last_task {
                Some(id) => print!("{}", wang_trace::render(&Tracer::open(&config::db_path())?.spans(id)?)),
                None => eprintln!("no task yet"),
            },
            "/cost" => println!("{}", Ledger::open(&config::db_path())?.summary(1, "today")?.short()),
            "/memory" => {
                let facts = wang_daemon::memory::Memory::new(config::memory_path()).facts();
                if facts.is_empty() {
                    println!("(no saved facts)");
                } else {
                    for (i, f) in facts.iter().enumerate() {
                        println!("{:>3}. {f}", i + 1);
                    }
                }
            }
            _ if line.starts_with('/')
                && wang_daemon::workflow::Workflow::from_name(line[1..].split_whitespace().next().unwrap_or("")).is_none() =>
            {
                eprintln!("unknown command {line} (workflows: /research /code /quick /general /plan <message>)")
            }
            _ => {
                if let Some(id) = run_message(&mut c, &mut p, &mut lines, &session, line, false, None).await? {
                    last_task = Some(id);
                }
            }
        }
    }
    Ok(())
}
