//! `vm`: throwaway Firecracker micro-VMs, with checkpoint, rollback and try-in-parallel.

use super::*;

pub(super) fn vm_definition() -> Value {
    json!({
        "name": "vm",
        "description": "Run shell commands in a throwaway Linux micro-VM (Firecracker, Debian with Python 3.12, root, no access to the user's files) instead of on the user's machine. Use it for big or risky jobs: installing packages, running untrusted or generated code, builds, experiments. Create files there with shell commands (heredocs). The VM persists across calls in this conversation and reaches only allowed domains. checkpoint saves its whole state (memory and files); rollback returns to the last checkpoint; try runs several alternative commands in parallel copies of the VM, scores each (optional score command: its last output line as a number, higher is better, or exit 0 = pass) and keeps the best copy; reset starts clean.",
        "input_schema": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["run", "checkpoint", "rollback", "try", "reset"]},
                "command": {"type": "string", "description": "run: the shell command (cwd /work)"},
                "commands": {"type": "array", "items": {"type": "string"}, "description": "try: alternative commands, one per VM copy"},
                "score": {"type": "string", "description": "try: command run after each alternative in its copy to score it"},
                "timeout_secs": {"type": "integer", "description": "Per command. Default 600."}
            },
            "required": ["action"]
        }
    })
}

pub(super) async fn vm_tool(input: &Value, ctx: &ToolCtx, session: &str) -> ToolOutput {
    let Some(vms) = &ctx.vm else { return ToolOutput::err("VMs are not available (run `wang vm setup`, and [vm] enabled)") };
    let action = match str_arg(input, "action") {
        Ok(a) => a,
        Err(e) => return e,
    };
    let timeout = Duration::from_secs(int_arg(input, "timeout_secs").unwrap_or(600).clamp(1, 3600));
    let fmt = |r: &wang_vm::Exec| {
        let mut notes = vec![];
        if r.timed_out {
            notes.push(format!("killed after the {}s time limit", timeout.as_secs()));
        }
        if r.truncated {
            notes.push("output truncated at 1 MiB".to_string());
        }
        format_exec(&r.exit.to_string(), r.stdout.as_bytes(), r.stderr.as_bytes(), &notes)
    };
    match action {
        "run" => {
            let cmd = match str_arg(input, "command") {
                Ok(c) => c,
                Err(e) => return e,
            };
            match vms.run(session, cmd, timeout).await {
                Ok(r) => ToolOutput { is_error: !r.ok(), ..ToolOutput::ok(fmt(&r)) },
                Err(e) => ToolOutput::err(format!("vm: {e:#}")),
            }
        }
        "checkpoint" => match vms.checkpoint(session).await {
            Ok(ms) => ToolOutput::ok(format!("checkpoint saved ({ms:.0} ms); rollback returns here")),
            Err(e) => ToolOutput::err(format!("vm: {e:#}")),
        },
        "rollback" => match vms.rollback(session).await {
            Ok(true) => ToolOutput::ok("rolled back to the last checkpoint"),
            Ok(false) => ToolOutput::ok("no checkpoint yet: started a clean VM"),
            Err(e) => ToolOutput::err(format!("vm: {e:#}")),
        },
        "reset" => {
            vms.reset(session).await;
            ToolOutput::ok("VM reset; the next command starts a clean VM")
        }
        "try" => {
            let commands: Vec<String> = input
                .get("commands")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|c| c.as_str().map(String::from)).collect())
                .unwrap_or_default();
            if commands.len() < 2 {
                return ToolOutput::err("try needs 'commands' with at least two alternatives");
            }
            let score = input.get("score").and_then(Value::as_str);
            match vms.try_parallel(session, &commands, score, timeout).await {
                Err(e) => ToolOutput::err(format!("vm: {e:#}")),
                Ok(t) => {
                    let mut out = format!("tried {} alternatives in parallel VM copies ({:.0} ms):\n", commands.len(), t.total_ms);
                    for (i, a) in t.attempts.iter().enumerate() {
                        let mark = if Some(i) == t.best { " ← kept" } else { "" };
                        out += &format!("\n## [{}] {}{mark}\n", i + 1, a.command);
                        match &a.run {
                            Ok(r) => {
                                if score.is_some() || !r.ok() {
                                    out += &format!("score: {}\n", a.score);
                                }
                                out += &cap_middle_str(&fmt(r), 2_000);
                            }
                            Err(e) => out += &format!("failed: {e}\n"),
                        }
                        if let Some(o) = &a.score_output {
                            out += &format!("score output: {}\n", cap_middle_str(o, 300));
                        }
                    }
                    out += &match t.best {
                        Some(b) => format!("\nThe VM now continues from alternative [{}].", b + 1),
                        None => "\nNo alternative finished; the VM is unchanged.".to_string(),
                    };
                    ToolOutput::ok(out)
                }
            }
        }
        other => ToolOutput::err(format!("unknown action '{other}' (run, checkpoint, rollback, try, reset)")),
    }
}
