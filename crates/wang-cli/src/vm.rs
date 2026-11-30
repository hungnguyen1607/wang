//! `wang vm ...`: Firecracker micro-VMs from the terminal.

use crate::prelude::*;

pub(crate) async fn vm_cmd(cfg: &Config, action: VmAction) -> Result<()> {
    use std::time::Duration;
    let jail = wang_jail::Jail::new()?;
    let vcfg = cfg.vm.to_cfg()?;
    let root = cfg.vm.root();
    match action {
        VmAction::Setup { image, rebuild } => {
            let opts = wang_vm::setup::SetupOpts { root, image, agent: None, cfg: vcfg, rebuild };
            wang_vm::setup::setup(&jail, &opts, &|m| eprintln!("  {m}")).await?;
            eprintln!("VMs ready: try `wang vm run python3 -c 'print(42)'`");
            Ok(())
        }
        VmAction::Run { command, boot } => {
            let assets = wang_vm::Assets::find(Some(&root))?;
            assets.clean_stale();
            let mut vm = if boot { wang_vm::Vm::boot(&jail, &assets, &vcfg).await? } else { wang_vm::start(&jail, &assets, &vcfg).await? };
            let r = vm.exec(&command.join(" "), Duration::from_secs(cfg.vm.timeout_secs)).await;
            let mem = vm.memory();
            vm.stop().await;
            let r = r?;
            print!("{}", r.stdout);
            eprint!("{}", r.stderr);
            eprintln!(
                "[vm ready in {:.0} ms ({}) · command {} ms · exit {} · {} MiB PSS]",
                vm.ready_ms,
                if boot { "cold boot" } else { "from snapshot" },
                r.ms,
                r.exit,
                mem.pss_bytes >> 20
            );
            if r.exit != 0 {
                std::process::exit(r.exit.clamp(1, 255));
            }
            Ok(())
        }
        VmAction::Try { setup, score, approaches } => {
            let assets = wang_vm::Assets::find(Some(&root))?;
            assets.clean_stale();
            let timeout = Duration::from_secs(cfg.vm.timeout_secs);
            let mut vm = wang_vm::start(&jail, &assets, &vcfg).await?;
            if let Some(s) = &setup {
                let r = vm.exec(s, timeout).await?;
                eprintln!("setup: exit {} in {} ms", r.exit, r.ms);
                if !r.ok() {
                    vm.stop().await;
                    bail!("setup failed:\n{}{}", r.stdout, r.stderr);
                }
            }
            let snap = vm.snapshot(&assets, true).await?;
            vm.stop().await;
            let tried = wang_vm::try_parallel(&jail, &assets, &snap, &vcfg, &approaches, score.as_deref(), timeout).await;
            snap.remove();
            let tried = tried?;
            for (i, a) in tried.attempts.iter().enumerate() {
                let mark = if Some(i) == tried.best { "★" } else { " " };
                match &a.run {
                    Ok(r) => println!("{mark} [{i}] score {:>6.2}  exit {:>3}  {:>6} ms  {}", a.score, r.exit, r.ms, a.command),
                    Err(e) => println!("{mark} [{i}] failed: {e}  {}", a.command),
                }
                if let Some(o) = &a.score_output {
                    for l in o.lines().rev().take(2).collect::<Vec<_>>().into_iter().rev() {
                        println!("        {l}");
                    }
                }
            }
            eprintln!("[{} VMs forked in {:.0} ms · all done in {:.0} ms]", approaches.len(), tried.fork_ms, tried.total_ms);
            if let Some(mut kept) = tried.kept {
                kept.stop().await;
            }
            Ok(())
        }
        VmAction::Bench { clones } => wang_vm::bench::run(&jail, &wang_vm::Assets::find(Some(&root))?, &vcfg, clones, &mut std::io::stdout()).await,
    }
}
