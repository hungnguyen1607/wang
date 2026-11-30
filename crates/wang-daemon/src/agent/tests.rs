use super::*;
use crate::model::testing::{Mock, resp};
use std::sync::Mutex;

pub fn agent(mock: Mock) -> Agent<Mock> {
    Agent::new(
        mock,
        Arc::new(Ledger::in_memory().unwrap()),
        Arc::new(Tracer::in_memory().unwrap()),
        ToolCtx::new(std::env::temp_dir()),
        Limits { max_steps: 5, tool_output_cap: 200, loop_fail_limit: 3, loop_repeat_limit: 4, ..Default::default() },
    )
}

#[tokio::test(flavor = "current_thread")]
async fn tool_loop_preserves_history_meters_and_traces() {
    let thinking = json!({"type": "thinking", "thinking": "", "signature": "sig123"});
    let mut first = resp(
        json!([thinking, {"type": "tool_use", "id": "t1", "name": "shell", "input": {"command": "seq 1 10000"}},
               {"type": "tool_use", "id": "t2", "name": "shell", "input": {"command": "echo two"}}]),
        "tool_use",
        0,
    );
    first.message_extra.insert("reasoning_details".into(), json!([{"type": "reasoning.text", "text": "x"}]));
    let a = agent(Mock::new(vec![
        first,
        resp(json!([{"type": "tool_use", "id": "t3", "name": "shell", "input": {"command": "echo two"}}]), "tool_use", 0),
        resp(json!([{"type": "text", "text": "Done."}]), "end_turn", 900),
    ]));
    let events = Mutex::new(Vec::new());
    let mut conv = Conversation::new("s1");
    let r = a.run_turn(&mut conv, "test", "count", &|e| events.lock().unwrap().push(e)).await.unwrap();
    assert_eq!(r.reply, "Done.");
    assert_eq!(r.calls, 3);
    assert_eq!(r.usage.cache_read_tokens, 900);
    assert!((r.cost_usd - 0.003).abs() < 1e-9);

    // user, assistant, user(results), assistant, user(results), assistant
    assert_eq!(conv.messages.len(), 6);
    assert_eq!(conv.messages[1]["content"][0], thinking);
    assert_eq!(conv.messages[1]["reasoning_details"][0]["text"], "x");
    let results = conv.messages[2]["content"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["tool_use_id"], "t1");
    assert!(results[0]["content"].as_str().unwrap().contains("chars omitted"));

    // append-only: each request's history is a prefix of the next
    let seen = a.client.seen.lock().unwrap();
    assert_eq!(seen[1][..1], seen[0][..]);
    assert_eq!(seen[2][..3], seen[1][..]);

    // events: tool starts/ends, repeat flagged, streamed text
    let ev = events.lock().unwrap();
    assert!(ev.contains(&ServerMsg::Text { delta: "Done.".into() }));
    let ends: Vec<_> = ev.iter().filter_map(|e| match e { ServerMsg::ToolEnd { repeated, trimmed, .. } => Some((*repeated, *trimmed)), _ => None }).collect();
    assert_eq!(ends.len(), 3);
    assert!(ends.iter().any(|(_, trimmed)| *trimmed));
    assert_eq!(ends.iter().filter(|(rep, _)| *rep).count(), 1);

    // trace: task + 3 steps + 3 model calls + 3 tool calls
    let spans = a.tracer.spans(r.task_id).unwrap();
    assert_eq!(spans.len(), 10);
    let root = spans.iter().find(|s| s.kind == "task").unwrap();
    assert_eq!(root.attrs["wang.outcome"], "done");
    assert_eq!(root.attrs["wang.steps"], 3);
    let text = wang_trace::render(&spans);
    assert!(text.contains("[repeat]"), "{text}");
    assert!(text.contains("tool shell"), "{text}");

    let s = a.ledger.summary(1, "today").unwrap();
    assert_eq!(s.calls, 3);
    assert_eq!(s.tool_calls, 3);
    assert_eq!(s.tool_repeats, 1);
}

#[tokio::test(flavor = "current_thread")]
async fn refusal_rolls_back_turn() {
    let a = agent(Mock::new(vec![
        resp(json!([{"type": "text", "text": "hi"}]), "end_turn", 0),
        resp(json!([]), "refusal", 0),
    ]));
    let mut conv = Conversation::new("s");
    a.run_turn(&mut conv, "test", "hello", &|_| {}).await.unwrap();
    assert_eq!(conv.messages.len(), 2);
    let r = a.run_turn(&mut conv, "test", "bad", &|_| {}).await.unwrap();
    assert!(r.reply.contains("declined"));
    assert_eq!(r.outcome, "refusal");
    assert_eq!(conv.messages.len(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn step_limit_then_continue_merges_user_message() {
    let tu = |id: &str| resp(json!([{"type": "tool_use", "id": id, "name": "shell", "input": {"command": format!("echo {id}")}}]), "tool_use", 0);
    let mut script: Vec<_> = (0..5).map(|i| tu(&format!("t{i}"))).collect();
    script.push(resp(json!([{"type": "text", "text": "finished"}]), "end_turn", 0));
    let a = agent(Mock::new(script));
    let mut conv = Conversation::new("s");
    let r = a.run_turn(&mut conv, "test", "loop", &|_| {}).await.unwrap();
    assert!(r.reply.contains("step limit"));
    assert_eq!(conv.messages.last().unwrap()["role"], "user");
    let r2 = a.run_turn(&mut conv, "test", "continue", &|_| {}).await.unwrap();
    assert_eq!(r2.reply, "finished");
    for w in conv.messages.windows(2) {
        assert_ne!(w[0]["role"], w[1]["role"]);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn truncated_tool_call_is_not_run() {
    let a = agent(Mock::new(vec![resp(
        json!([{"type": "tool_use", "id": "t", "name": "shell", "input": {"_invalid_arguments": "{\"comm"}}]),
        "max_tokens",
        0,
    )]));
    let mut conv = Conversation::new("s");
    let r = a.run_turn(&mut conv, "test", "x", &|_| {}).await.unwrap();
    assert_eq!(r.outcome, "max_tokens");
    assert_eq!(conv.messages.len(), 1);
    assert_eq!(a.ledger.summary(1, "t").unwrap().tool_calls, 0);
}

fn tu(id: &str, cmd: &str) -> crate::model::ModelResponse {
    resp(json!([{"type": "tool_use", "id": id, "name": "shell", "input": {"command": cmd}}]), "tool_use", 0)
}

#[tokio::test(flavor = "current_thread")]
async fn same_failing_call_aborts_and_alerts() {
    let rec = Arc::new(crate::notify::testing::Recorder::default());
    let a = agent(Mock::new(vec![tu("a", "cat /nope/x"), tu("b", "echo ok"), tu("c", "cat /nope/x"), tu("d", "cat /nope/x")]))
        .with_notifier(Some(rec.clone()));
    let mut conv = Conversation::new("s");
    let streamed = std::sync::Mutex::new(String::new());
    let r = a
        .run_turn(&mut conv, "test", "read the file", &|e| {
            if let ServerMsg::Text { delta } = e {
                streamed.lock().unwrap().push_str(&delta);
            }
        })
        .await
        .unwrap();
    assert_eq!(r.outcome, "loop_aborted");
    assert!(streamed.lock().unwrap().contains("I stopped this task"));
    assert_eq!(r.calls, 4);
    assert!(r.reply.contains("shell: cat /nope/x) failed 3 times"), "{}", r.reply);
    assert!(r.reply.contains("No such file"), "{}", r.reply);
    let sent = rec.0.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].title, format!("wang: task #{} stopped (loop)", r.task_id));
    assert!(sent[0].message.contains("read the file"));
    // history stays continuable: ends with the tool results
    assert_eq!(conv.messages.last().unwrap()["role"], "user");
    // recorded everywhere
    let st = a.ledger.stats(None, "all").unwrap();
    assert_eq!(st.outcomes, vec![("loop_aborted".to_string(), 1)]);
    assert_eq!(st.failing_calls[0].failures, 3);
    let spans = a.tracer.spans(r.task_id).unwrap();
    assert_eq!(spans[0].attrs["wang.outcome"], "loop_aborted");
    assert!(spans.iter().any(|s| s.attrs.get("wang.loop.call").is_some()));
}

#[tokio::test(flavor = "current_thread")]
async fn same_successful_call_repeated_aborts() {
    let a = agent(Mock::new((0..4).map(|i| tu(&format!("t{i}"), "echo same")).collect()));
    let mut conv = Conversation::new("s");
    let r = a.run_turn(&mut conv, "test", "x", &|_| {}).await.unwrap();
    assert_eq!(r.outcome, "loop_aborted");
    assert!(r.reply.contains("was made 4 times"), "{}", r.reply);
}

#[tokio::test(flavor = "current_thread")]
async fn different_failing_calls_do_not_abort() {
    let mut script: Vec<_> = (0..3).map(|i| tu(&format!("t{i}"), &format!("cat /nope/{i}"))).collect();
    script.push(resp(json!([{"type": "text", "text": "Those files don't exist."}]), "end_turn", 0));
    let a = agent(Mock::new(script));
    let mut conv = Conversation::new("s");
    let r = a.run_turn(&mut conv, "test", "x", &|_| {}).await.unwrap();
    assert_eq!(r.outcome, "done");
}

#[tokio::test(flavor = "current_thread")]
async fn identical_output_is_deduped() {
    let mut script = vec![tu("a", "seq 1 300"), tu("b", "seq 1 300")];
    script.push(resp(json!([{"type": "text", "text": "ok"}]), "end_turn", 0));
    let a = agent(Mock::new(script));
    let mut conv = Conversation::new("s");
    let r = a.run_turn(&mut conv, "test", "x", &|_| {}).await.unwrap();
    assert_eq!(r.outcome, "done");
    let first = conv.messages[2]["content"][0]["content"].as_str().unwrap();
    let second = conv.messages[4]["content"][0]["content"].as_str().unwrap();
    assert!(first.contains("exit code: 0"));
    assert_eq!(second, "[output identical to the earlier identical call a; not repeated to save tokens]");
    let spans = a.tracer.spans(r.task_id).unwrap();
    assert_eq!(spans.iter().filter(|s| s.attrs.get("wang.tool.deduped") == Some(&json!(true))).count(), 1);
}

#[test]
fn persona_shapes_prompt_not_rules() {
    let plain = system_prompt(&Persona::default());
    assert!(plain.starts_with("You are wang,") && plain.ends_with(SYSTEM_RULES));
    assert!(!plain.contains("Personality") && !plain.contains("three tools"));
    let p = Persona { name: "Jarvis".into(), user_name: "Hung".into(), style: "dry wit, calls me sir.".into(), ..Default::default() };
    let s = system_prompt(&p);
    assert!(s.starts_with("You are Jarvis,") && s.contains("The user's name is Hung.") && s.contains("calls me sir. This shapes"), "{s}");
    assert!(s.ends_with(SYSTEM_RULES));
    assert_eq!(p.reply_guidance("telegram"), None);
    assert_eq!(p.reply_guidance("voice"), Some(DEFAULT_SPOKEN_STYLE));
    let custom = Persona { spoken_style: "one sentence".into(), ..Default::default() };
    assert_eq!(custom.reply_guidance("voice"), Some("one sentence"));
}

#[tokio::test(flavor = "current_thread")]
async fn voice_messages_get_spoken_guidance() {
    let a = agent(Mock::new(vec![resp(json!([{"type": "text", "text": "Sure."}]), "end_turn", 0)]))
        .with_persona(Persona { name: "Jarvis".into(), ..Default::default() });
    let mut conv = Conversation::new("s");
    a.run_turn(&mut conv, "voice", "/general what time is it", &|_| {}).await.unwrap();
    let sent = conv.messages[0]["content"][0]["text"].as_str().unwrap();
    assert!(sent.contains("[spoken reply] Your reply will be read aloud"), "{sent}");
    let sys = a.client.systems.lock().unwrap()[0].clone();
    assert!(sys.starts_with("You are Jarvis,"), "{sys}");
}

#[tokio::test(flavor = "current_thread")]
async fn dedupe_off_sends_full_output() {
    let mut script = vec![tu("a", "seq 1 300"), tu("b", "seq 1 300")];
    script.push(resp(json!([{"type": "text", "text": "ok"}]), "end_turn", 0));
    let mut a = agent(Mock::new(script));
    a.limits.dedupe = false;
    let mut conv = Conversation::new("s");
    let r = a.run_turn(&mut conv, "test", "x", &|_| {}).await.unwrap();
    assert_eq!(r.outcome, "done");
    let first = conv.messages[2]["content"][0]["content"].as_str().unwrap();
    let second = conv.messages[4]["content"][0]["content"].as_str().unwrap();
    assert_eq!(first, second);
    assert!(second.contains("exit code: 0"));
}

#[tokio::test(flavor = "current_thread")]
async fn budget_pauses_task() {
    // each mock call costs $0.001; budget $0.0025 allows 3 calls, then pauses
    let rec = Arc::new(crate::notify::testing::Recorder::default());
    let mut a = agent(Mock::new((0..5).map(|i| tu(&format!("t{i}"), &format!("echo {i}"))).collect()))
        .with_notifier(Some(rec.clone()));
    a.limits.budget_usd = 0.0025;
    let mut conv = Conversation::new("s");
    let r = a.run_turn(&mut conv, "test", "x", &|_| {}).await.unwrap();
    assert_eq!(r.outcome, "budget_paused");
    assert_eq!(r.calls, 3);
    assert!(r.reply.contains("budget"), "{}", r.reply);
    assert_eq!(rec.0.lock().unwrap().len(), 1);
    // history ends with tool results, so "continue" merges cleanly
    assert_eq!(conv.messages.last().unwrap()["role"], "user");
}

fn appr_agent(script: Vec<crate::model::ModelResponse>) -> (Agent<Mock>, Arc<Approvals>) {
    let appr = Arc::new(Approvals::new(None, std::time::Duration::from_secs(5)));
    (agent(Mock::new(script)).with_approvals(Some(appr.clone())), appr)
}

#[tokio::test(flavor = "current_thread")]
async fn approval_granted_runs_denied_doesnt() {
    // ToolCtx::new has the sandbox off, so every shell call needs approval.
    for allow in [true, false] {
        let (a, appr) = appr_agent(vec![tu("t", "echo approved-ran"), resp(json!([{"type": "text", "text": "fin"}]), "end_turn", 0)]);
        let seen = Mutex::new(vec![]);
        let mut conv = Conversation::new("s");
        let r = a
            .run_turn(&mut conv, "test", "x", &|e| {
                if let ServerMsg::ApprovalRequest { id, .. } = &e {
                    assert!(appr.resolve(id, allow));
                }
                seen.lock().unwrap().push(e);
            })
            .await
            .unwrap();
        assert_eq!(r.outcome, "done");
        let result = conv.messages[2]["content"][0]["content"].as_str().unwrap().to_string();
        if allow {
            assert!(result.contains("approved-ran"), "{result}");
        } else {
            assert!(result.contains("denied"), "{result}");
            assert!(!result.contains("approved-ran"));
        }
        let decision = if allow { "approved" } else { "denied" };
        assert!(seen.lock().unwrap().iter().any(|e| matches!(e, ServerMsg::ApprovalResult { decision: d, .. } if d == decision)));
        let spans = a.tracer.spans(r.task_id).unwrap();
        let ap = spans.iter().find(|s| s.kind == "approval").unwrap();
        assert_eq!(ap.attrs["wang.approval.decision"], decision);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn memory_is_attached_to_the_user_message() {
    let p = std::env::temp_dir().join(format!("wang-agentmem-{}.md", std::process::id()));
    let _ = std::fs::remove_file(&p);
    let mem = Arc::new(crate::memory::Memory::new(p.clone()));
    mem.add("The user's dentist is Dr. Lee", "2026-11-07").unwrap();
    let mut a = agent(Mock::new(vec![resp(json!([{"type": "text", "text": "ok"}]), "end_turn", 0)]));
    a.ctx = a.ctx.clone().with_memory(Some(mem));
    let mut conv = Conversation::new("s");
    a.run_turn(&mut conv, "test", "book my dentist", &|_| {}).await.unwrap();
    let seen = a.client.seen.lock().unwrap().clone();
    let sent = seen[0][0]["content"][0]["text"].as_str().unwrap();
    assert!(sent.starts_with("book my dentist"));
    assert!(sent.contains("[From your saved memory; may be relevant]\n- The user's dentist is Dr. Lee"), "{sent}");
    std::fs::remove_file(p).ok();
}

#[tokio::test(flavor = "current_thread")]
async fn long_history_is_compacted() {
    let mut a = agent(Mock::new(vec![
        resp(json!([{"type": "text", "text": "SUMMARY: user is planning a trip to Kyoto"}]), "end_turn", 0),
        resp(json!([{"type": "text", "text": "sure"}]), "end_turn", 0),
    ]));
    a.limits.compact_at_tokens = 1000;
    a.limits.compact_keep_turns = 1;
    let mut conv = Conversation::new("s");
    for (u, r) in [("plan kyoto", "ok"), ("hotels?", "here"), ("trains?", "here")] {
        conv.push_user_text(u);
        conv.messages.push(json!({"role": "assistant", "content": [{"type": "text", "text": r}]}));
    }
    conv.last_prompt_tokens = 5000;
    let r = a.run_turn(&mut conv, "test", "what about food", &|_| {}).await.unwrap();
    assert_eq!(r.reply, "sure");
    assert_eq!(r.calls, 1, "the compaction call is not a step");
    // summary + last user turn ("trains?") kept, then the new turn
    let first = conv.messages[0]["content"][0]["text"].as_str().unwrap();
    assert!(first.contains("SUMMARY: user is planning a trip to Kyoto"), "{first}");
    assert_eq!(conv.messages[0]["content"][1]["text"], "trains?");
    assert_eq!(conv.messages.len(), 4);
    for w in conv.messages.windows(2) {
        assert_ne!(w[0]["role"], w[1]["role"]);
    }
    // the compaction request carried no tools and the old turns
    let seen = a.client.seen.lock().unwrap();
    assert!(seen[0][0]["content"][0]["text"].as_str().unwrap().contains("plan kyoto"));
    // its cost is part of the task
    assert_eq!(a.ledger.summary(1, "t").unwrap().calls, 2);
}

/// A configured local summarizer that can't run falls back to the main model.
#[tokio::test(flavor = "current_thread")]
async fn compaction_falls_back_when_the_local_model_fails() {
    let mut a = agent(Mock::new(vec![
        resp(json!([{"type": "text", "text": "SUMMARY from main model"}]), "end_turn", 0),
        resp(json!([{"type": "text", "text": "sure"}]), "end_turn", 0),
    ]));
    let jail = match wang_jail::Jail::new() {
        Ok(j) => Arc::new(j),
        Err(_) => return, // no sandbox on this machine
    };
    let bogus = crate::model::local::LocalCfg {
        dir: std::env::temp_dir().join("wang-no-such-local-model"),
        threads: 1,
        ctx: 4096,
        memory_bytes: 1 << 30,
        idle_timeout: std::time::Duration::from_secs(60),
    };
    a.summarizer = Some(crate::model::local::LocalModel::new(jail, bogus));
    a.limits.compact_at_tokens = 1000;
    a.limits.compact_keep_turns = 1;
    let mut conv = Conversation::new("s");
    for (u, r) in [("plan kyoto", "ok"), ("hotels?", "here")] {
        conv.push_user_text(u);
        conv.messages.push(json!({"role": "assistant", "content": [{"type": "text", "text": r}]}));
    }
    conv.last_prompt_tokens = 5000;
    a.run_turn(&mut conv, "test", "food?", &|_| {}).await.unwrap();
    assert!(conv.messages[0]["content"][0]["text"].as_str().unwrap().contains("SUMMARY from main model"));
}

/// The real local model summarizes for $0 (skipped unless `wang local setup` has been run).
#[tokio::test(flavor = "current_thread")]
async fn compaction_uses_the_local_model() {
    let cfg = crate::config::LocalConfig::default().to_cfg().unwrap();
    let helper = std::env::current_exe().unwrap().parent().unwrap().parent().unwrap().join("jail");
    if !cfg.ready() || !helper.exists() {
        eprintln!("skipping: needs `wang local setup` and {}", helper.display());
        return;
    }
    let jail = Arc::new(wang_jail::Jail::with_helper(helper).unwrap());
    let mut a = agent(Mock::new(vec![resp(json!([{"type": "text", "text": "sure"}]), "end_turn", 0)]));
    a.summarizer = Some(crate::model::local::LocalModel::new(jail, cfg));
    a.limits.compact_at_tokens = 1000;
    a.limits.compact_keep_turns = 1;
    let mut conv = Conversation::new("s");
    for (u, r) in [("I'm planning a trip to Kyoto in April", "Nice, April is cherry blossom season."), ("budget is 2000 dollars", "noted")] {
        conv.push_user_text(u);
        conv.messages.push(json!({"role": "assistant", "content": [{"type": "text", "text": r}]}));
    }
    conv.last_prompt_tokens = 5000;
    a.run_turn(&mut conv, "test", "what about food", &|_| {}).await.unwrap();
    let first = conv.messages[0]["content"][0]["text"].as_str().unwrap().to_lowercase();
    // (What the 1.5B model writes varies run to run, so only that it summarized is checked.)
    assert!(first.contains("summary of our earlier conversation") && first.len() > 80, "{first}");
    // The main model saw only the real turn, and the summary was recorded at $0.
    assert_eq!(a.client.seen.lock().unwrap().len(), 1);
    let s = a.ledger.summary(1, "t").unwrap();
    assert_eq!(s.calls, 2);
    assert!((s.cost_usd - 0.001).abs() < 1e-9, "only the main model's call costs: {}", s.cost_usd);
    a.summarizer.as_ref().unwrap().stop().await;
}

#[test]
fn local_bench_fixture_and_recall() {
    use crate::model::local::{BENCH_FACTS, bench_transcript, fact_recall};
    let t = bench_transcript().to_lowercase().replace("2.0", "2");
    assert!(BENCH_FACTS.iter().all(|f| t.contains(f)), "every fact is in the transcript");
    assert_eq!(fact_recall("FastAPI shop-api 5433 SQLAlchemy 2.0 Decimal -x staging Friday orders").0, 1.0);
    assert_eq!(fact_recall("nothing").1.len(), BENCH_FACTS.len());
}

#[tokio::test(flavor = "current_thread")]
async fn workflow_guides_and_gates_tools() {
    let a = agent(Mock::new(vec![
        resp(json!([{"type": "tool_use", "id": "t1", "name": "shell", "input": {"command": "ls"}}]), "tool_use", 0),
        resp(json!([{"type": "text", "text": "found it"}]), "end_turn", 0),
    ]));
    let mut conv = Conversation::new("s");
    let r = a.run_turn(&mut conv, "test", "/research rust async runtimes", &|_| {}).await.unwrap();
    assert_eq!(r.workflow, Workflow::Research);
    assert!(r.footer().contains(" research "), "{}", r.footer());
    let seen = a.client.seen.lock().unwrap().clone();
    let sent = seen[0][0]["content"][0]["text"].as_str().unwrap();
    assert!(sent.starts_with("rust async runtimes"), "prefix stripped: {sent}");
    assert!(sent.contains("[wang workflow: research]") && sent.contains("two independent sources"), "{sent}");
    // shell isn't part of research: refused, with the right tools named
    let result = &seen[1].last().unwrap()["content"][0];
    assert_eq!(result["is_error"], true);
    assert!(result["content"].as_str().unwrap().contains("doesn't use shell. Use one of: web_fetch, browser"), "{result}");
    // general: no gate, no guidance
    let a = agent(Mock::new(vec![resp(json!([{"type": "text", "text": "ok"}]), "end_turn", 0)]));
    let r = a.run_turn(&mut Conversation::new("s"), "test", "/general hello there", &|_| {}).await.unwrap();
    assert_eq!(r.workflow, Workflow::General);
    assert!(!a.client.seen.lock().unwrap()[0][0]["content"][0]["text"].as_str().unwrap().contains("[wang workflow"));
}
