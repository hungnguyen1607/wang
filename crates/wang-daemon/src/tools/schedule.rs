//! `schedule`: tasks wang runs later or repeatedly on its own.

use super::*;

pub(super) fn schedule_definition() -> Value {
    json!({
        "name": "schedule",
        "description": "Schedule a task for wang to do later or repeatedly on its own (a morning briefing, a reminder, a periodic check); the result is sent to the user where this conversation happens (Telegram chat, or their alerts). The task text runs later without this conversation, so make it self-contained. Also lists and removes this conversation's schedules.",
        "input_schema": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["add", "list", "remove"]},
                "when": {"type": "string", "description": "add: plain English, e.g. 'every weekday at 8am', 'every monday at 18:30', 'every 2 hours', 'in 20 minutes', 'tomorrow at 9am', 'at 2026-12-01 09:00'"},
                "task": {"type": "string", "description": "add: what to do, self-contained (e.g. 'Summarize the top 5 Hacker News posts with links')"},
                "id": {"type": "integer", "description": "remove: the schedule's number"}
            },
            "required": ["action"]
        }
    })
}

pub(super) fn schedule_tool(input: &Value, ctx: &ToolCtx, session: &str) -> ToolOutput {
    let Some(store) = &ctx.schedules else { return ToolOutput::err("scheduling isn't available here") };
    let action = match str_arg(input, "action") {
        Ok(a) => a,
        Err(e) => return e,
    };
    let r: anyhow::Result<String> = (|| match action {
        "add" => {
            let when = input.get("when").and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("add needs 'when'"))?;
            let task = input.get("task").and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("add needs 'task'"))?;
            let s = store.add(when, task, session, chrono::Local::now())?;
            Ok(format!(
                "Scheduled #{}: {} (next {}). Results go to {}.",
                s.id,
                s.rule.describe(),
                s.next_run.map(|t| t.format("%a %b %-d %H:%M").to_string()).unwrap_or_default(),
                if session.starts_with("tg-") { "this Telegram chat" } else { "the user's alerts" }
            ))
        }
        "list" => Ok(crate::schedule::render(&store.list(Some(session))?)),
        "remove" => {
            let id = input.get("id").and_then(Value::as_i64).ok_or_else(|| anyhow::anyhow!("remove needs 'id'"))?;
            Ok(if store.remove(id, Some(session))? { format!("Removed schedule #{id}.") } else { format!("No schedule #{id} in this conversation.") })
        }
        other => Err(anyhow::anyhow!("unknown action '{other}' (add, list, remove)")),
    })();
    match r {
        Ok(t) => ToolOutput::ok(t),
        Err(e) => ToolOutput::err(format!("{e:#}")),
    }
}
