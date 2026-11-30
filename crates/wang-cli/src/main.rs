//! `wang`: the command-line entry point. Parses the command (`cli.rs`) and hands it to the
//! module that runs it.

mod browse;
mod chat;
mod cli;
mod init;
mod local;
mod mcp_cmd;
mod phone;
mod service;
mod setup;
mod skill;
mod vm;
mod voice;

/// What every command module uses.
mod prelude {
    pub(crate) use std::io::{IsTerminal, Write};
    pub(crate) use std::os::unix::fs::PermissionsExt;
    pub(crate) use std::path::PathBuf;
    pub(crate) use anyhow::{Context, Result, bail};
    pub(crate) use clap::{Parser, Subcommand, ValueEnum};
    pub(crate) use serde_json::json;
    pub(crate) use tokio::io::AsyncBufReadExt;
    pub(crate) use wang_daemon::config::{self, Config};
    pub(crate) use wang_daemon::protocol::{ClientMsg, ServerMsg};
    pub(crate) use wang_daemon::server::Client;
    pub(crate) use wang_tokens::Ledger;
    pub(crate) use wang_trace::Tracer;
    pub(crate) use crate::cli::*;
    pub(crate) use crate::{init, setup};
}

use crate::prelude::*;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    // When wang's binary is mounted into a jail as the helper, it runs that and exits here.
    wang_jail::helper::dispatch();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("WANG_LOG")
                .unwrap_or_else(|_| "wang_daemon=info,wang_cli=info,wang_proxy=info".into()),
        )
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();
    let cli = Cli::parse();
    config::migrate_from_warp();
    let cfg_path = cli.config.clone().unwrap_or_else(config::config_path);

    let Some(cmd) = cli.cmd else {
        return chat::bare(&cfg_path).await;
    };
    match cmd {
        Cmd::Task(words) => chat::task(&cfg_path, words.join(" ")).await,
        Cmd::Setup { step } => setup::setup(&cfg_path, step).await,
        Cmd::Doctor => {
            config::load_env();
            let cfg = Config::load(&cfg_path)?;
            println!("wang doctor\n");
            setup::print_doctor(&setup::doctor(&cfg).await);
            Ok(())
        }
        Cmd::Init => {
            init::init(&cfg_path)?;
            println!("\nNext: `wang setup` (guided), or put OPENROUTER_API_KEY=... in {} and run `wang`.", config::env_path().display());
            Ok(())
        }
        Cmd::Run => {
            config::load_env();
            let cfg = Config::load(&cfg_path)?;
            wang_daemon::daemon::run(&cfg).await
        }
        Cmd::Chat { message, session, new } => chat::chat(message.join(" "), session, new).await,
        Cmd::Cost { period } => {
            let (days, label) = match period {
                Period::Today => (1, "today"),
                Period::Week => (7, "last 7 days"),
                Period::Month => (30, "last 30 days"),
            };
            print!("{}", Ledger::open(&config::db_path())?.summary(days, label)?);
            Ok(())
        }
        Cmd::Stats { period } => {
            let (days, label) = match period {
                StatsPeriod::Today => (Some(1), "today"),
                StatsPeriod::Week => (Some(7), "last 7 days"),
                StatsPeriod::Month => (Some(30), "last 30 days"),
                StatsPeriod::All => (None, "all time"),
            };
            print!("{}", Ledger::open(&config::db_path())?.stats(days, label)?);
            Ok(())
        }
        Cmd::Proxy(cli) => wang_proxy::main(cli).await,
        Cmd::Schedule { action } => {
            let store = wang_daemon::schedule::Store::open(&config::db_path())?;
            match action {
                ScheduleAction::Add { when, task } => {
                    let s = store.add(&when, &task.join(" "), "cli", chrono::Local::now())?;
                    println!(
                        "scheduled #{}: {} · next {}",
                        s.id,
                        s.rule.describe(),
                        s.next_run.map(|t| t.format("%a %b %-d %H:%M").to_string()).unwrap_or_default()
                    );
                    println!("Results go to your alerts (ntfy / Telegram) and `wang schedule list`. The daemon must be running.");
                }
                ScheduleAction::List => print!("{}", wang_daemon::schedule::render(&store.list(None)?)),
                ScheduleAction::Rm { id } => {
                    if !store.remove(id, None)? {
                        bail!("no schedule #{id}");
                    }
                    println!("removed #{id}");
                }
            }
            Ok(())
        }
        Cmd::Mcp { action: Some(a), .. } => mcp_cmd::run(&cfg_path, a).await,
        Cmd::Mcp { via_daemon: true, session, socket, .. } => wang_daemon::daemon::run_mcp_proxy(socket.unwrap_or_else(config::socket_path), session).await,
        Cmd::Mcp { .. } => {
            config::load_env();
            let cfg = Config::load(&cfg_path)?;
            wang_daemon::daemon::run_mcp(&cfg).await
        }
        Cmd::Skill { action } => skill::skill_cmd(action),
        Cmd::Local { action } => {
            let cfg = Config::load(&cfg_path)?;
            local::local_cmd(&cfg, action).await
        }
        Cmd::Vm { action } => {
            let cfg = Config::load(&cfg_path)?;
            vm::vm_cmd(&cfg, action).await
        }
        Cmd::Login { sites } => {
            let cfg = Config::load(&cfg_path)?;
            browse::login(&cfg, &sites).await
        }
        Cmd::Browse { urls, part, stats } => {
            let cfg = Config::load(&cfg_path)?;
            browse::browse(&cfg, &urls, part, stats).await
        }
        Cmd::Notify { action: NotifyAction::Test } => {
            use wang_daemon::notify::{Notice, Notify, Ntfy};
            config::load_env();
            let cfg = Config::load(&cfg_path)?;
            let n = Ntfy::from_config(&cfg.ntfy)?
                .context("no ntfy topic configured: set [ntfy] topic in ~/.config/wang/config.toml")?;
            n.send(&Notice {
                title: "wang test".into(),
                message: "If you can read this, wang alerts work.".into(),
                priority: 3,
                tags: vec!["white_check_mark".into()],
                approval_id: None,
            })
            .await?;
            println!("sent a test notification to {}", n.describe());
            Ok(())
        }
        Cmd::Trace { task } => {
            let tracer = Tracer::open(&config::db_path())?;
            let id = match task {
                Some(id) => id,
                None => tracer.latest_task()?.context("no tasks traced yet")?,
            };
            print!("{}", wang_trace::render(&tracer.spans(id)?));
            Ok(())
        }
        Cmd::Rate { verdict, task } => init::rate(task, matches!(verdict, Verdict::Good)).map(|id| {
            println!("task #{id} rated {}", if matches!(verdict, Verdict::Good) { "👍" } else { "👎" });
        }),
        Cmd::Service { action: ServiceAction::Install } => service::service_install(),
        Cmd::Voice { action, wake, session, new } => {
            config::load_env();
            let cfg = Config::load(&cfg_path)?;
            voice::voice_cmd(&cfg, &cfg_path, action, wake, session, new).await
        }
        Cmd::Eval { live, routing, only, arms, trials, max_usd, show, dir } => {
            if let Some(run) = show {
                print!("{}", wang_evals::Report::load(&run.join("report.json"))?);
                return Ok(());
            }
            config::load_env();
            let cfg = Config::load(&cfg_path)?;
            let cheap = routing.then(|| cfg.routing.cheap_model.clone());
            let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
            let arm_tag = if arms == [wang_evals::Arm::Wang] { String::new() } else { format!("-{}", arms.iter().map(|a| a.name()).collect::<Vec<_>>().join("+")) };
            let out = dir.join("runs").join(format!("{stamp}-{}{}{arm_tag}", if live { "live" } else { "replay" }, if routing { "-routed" } else { "" }));
            let opts = wang_evals::RunOpts {
                mode: if live { wang_evals::Mode::Live } else { wang_evals::Mode::Replay },
                suite: dir.join("tasks"),
                cassettes: dir.join("cassettes"),
                out: out.clone(),
                routing: cheap,
                only,
                arms,
                trials,
                max_usd,
            };
            let report = wang_evals::run(cfg, &opts).await?;
            print!("{report}");
            println!("  saved {}", out.display());
            if let Some(prev) = wang_evals::latest_run(&dir.join("runs"), &out) {
                let c = wang_evals::compare(&wang_evals::Report::load(&prev.join("report.json"))?, &report);
                print!("\n{}", c.text);
                if !c.regressions.is_empty() {
                    std::process::exit(1);
                }
            }
            Ok(())
        }
        Cmd::Bench { levels, tasks, latency_ms, min_free_mb, no_sandbox, out } => {
            let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
            let out = out.unwrap_or_else(|| PathBuf::from("bench/runs").join(format!("{stamp}{}", if no_sandbox { "-nosandbox" } else { "" })));
            let opts = wang_bench::BenchOpts {
                levels,
                tasks_per_agent: tasks,
                latency: std::time::Duration::from_millis(latency_ms),
                min_free_mb,
                sandbox: !no_sandbox,
                out: out.clone(),
                ..Default::default()
            };
            eprintln!("{}", wang_bench::HEADER);
            let report = wang_bench::run(&opts, |l| eprintln!("{l}")).await?;
            println!("\n{report}");
            println!("  saved {}", out.join("report.json").display());
            Ok(())
        }
        Cmd::Approve { id } => chat::send_approval(&id, true).await.map(|_| println!("approved")),
        Cmd::Deny { id } => chat::send_approval(&id, false).await.map(|_| println!("denied")),
        Cmd::Memory { fact } => {
            let m = wang_daemon::memory::Memory::new(config::memory_path());
            if fact.is_empty() {
                let facts = m.facts();
                println!("{} ({} facts)", m.path().display(), facts.len());
                for f in facts {
                    println!("- {f}");
                }
            } else {
                let date = chrono::Local::now().format("%Y-%m-%d").to_string();
                println!("{}", m.add(&fact.join(" "), &date)?);
            }
            Ok(())
        }
    }
}

