//! `wang local ...`: the small local model (llama.cpp in the jail) for $0 history summaries.

use crate::prelude::*;

pub(crate) const LLAMA_URL: &str = "https://github.com/ggml-org/llama.cpp/releases/download/b12200/llama-b12200-bin-ubuntu-x64.tar.gz";
pub(crate) const LLAMA_SHA256: &str = "38f7018ee6b2f42dd5313fb5fd13a39fdddcd4d6dd0b8333cb4d3c0b85e48644";
pub(crate) const MODEL_URL: &str = "https://huggingface.co/Qwen/Qwen2.5-1.5B-Instruct-GGUF/resolve/main/qwen2.5-1.5b-instruct-q4_k_m.gguf";
pub(crate) const MODEL_SHA256: &str = "6a1a2eb6d15622bf3c96857206351ba97e1af16c30d7a74ee38970e434e9407e";

pub(crate) async fn local_cmd(cfg: &Config, action: LocalAction) -> Result<()> {
    use wang_daemon::model::local::{LocalModel, bench_transcript, fact_recall};
    let lcfg = cfg.local.to_cfg()?;
    let log = |m: &str| eprintln!("  {m}");
    if let LocalAction::Setup = action {
        std::fs::create_dir_all(&lcfg.dir)?;
        if lcfg.server().is_none() {
            let tgz = lcfg.dir.join("llama.tgz");
            wang_vm::setup::download(LLAMA_URL, &tgz, LLAMA_SHA256, &log).await?;
            let st = std::process::Command::new("tar").arg("xzf").arg(&tgz).arg("-C").arg(&lcfg.dir).status()?;
            if !st.success() {
                bail!("extracting llama.cpp failed");
            }
            std::fs::remove_file(&tgz).ok();
        }
        wang_vm::setup::download(MODEL_URL, &lcfg.model(), MODEL_SHA256, &log).await?;
        eprintln!("local model ready: {} + Qwen2.5-1.5B-Instruct (Q4_K_M). Try `wang local bench`.", lcfg.server().unwrap().display());
        return Ok(());
    }
    if !lcfg.ready() {
        bail!("local model not set up: run `wang local setup`");
    }
    let jail = std::sync::Arc::new(wang_jail::Jail::new()?);
    let m = LocalModel::new(jail, lcfg.clone());
    match action {
        LocalAction::Setup => unreachable!(),
        LocalAction::Ask { prompt } => {
            let r = m.chat("You are a concise assistant.", &prompt.join(" "), 400).await?;
            println!("{}", r.text);
            eprintln!("[{} → {} tokens · {} ms · {:.0} tok/s]", r.prompt_tokens, r.output_tokens, r.ms, r.gen_tok_s);
        }
        LocalAction::Bench => {
            let transcript = bench_transcript();
            let r = m.chat(wang_daemon::model::local::LOCAL_COMPACT_SYSTEM, &format!("Conversation:\n\n{transcript}"), 500).await?;
            let start_ms = *m.start_ms.lock().unwrap();
            let mem = m.memory_bytes().await.unwrap_or(0);
            let (recall, missing) = fact_recall(&r.text);
            // What the same summary would cost on the main model.
            let usage = wang_tokens::Usage { input_tokens: r.prompt_tokens, output_tokens: r.output_tokens, ..Default::default() };
            let main = cfg.model.model_id();
            let would = wang_tokens::cost_usd(&main, &usage);
            println!("local model bench (Qwen2.5-1.5B-Instruct Q4_K_M, {} threads, CPU)", lcfg.threads);
            println!("  cold start in the jail      {start_ms:.0} ms");
            println!("  summary of a {}-token conversation: {} ms ({:.0} prompt tok/s, {:.0} gen tok/s, {} tokens out)",
                r.prompt_tokens, r.ms, r.prompt_tok_s, r.gen_tok_s, r.output_tokens);
            println!("  memory (cgroup)             {} MiB", mem >> 20);
            println!("  facts kept                  {:.0}%{}", recall * 100.0,
                if missing.is_empty() { String::new() } else { format!(" (missing: {})", missing.join(", ")) });
            println!("  cost                        $0 (on {main}: ${would:.5})");
            let r2 = m.chat(wang_daemon::model::local::LOCAL_COMPACT_SYSTEM, &format!("Conversation:\n\n{transcript}"), 500).await?;
            println!("  warm repeat                 {} ms", r2.ms);
            println!("\n--- summary ---\n{}", r.text);
        }
    }
    m.stop().await;
    Ok(())
}
