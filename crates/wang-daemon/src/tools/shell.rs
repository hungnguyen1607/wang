//! `shell`: run a command in wang-jail, with the `[sandbox]` policy (privileged commands get
//! write paths and network, and ask first).

use super::*;

pub(super) fn sandbox_info(r: &wang_jail::JailResult) -> SandboxInfo {
    SandboxInfo {
        setup_ms: r.setup_ms,
        wall_ms: r.wall_ms,
        peak_memory_bytes: r.usage.peak_memory_bytes,
        cpu_ms: r.usage.cpu_usec.map(|u| u as f64 / 1e3),
        oom_killed: r.oom_killed(),
        pids_limit_hits: r.usage.pids_limit_hits,
        timed_out: r.timed_out,
        blocked: r.blocked_hosts.clone(),
    }
}

pub(super) fn format_exec(code: &str, stdout: &[u8], stderr: &[u8], notes: &[String]) -> String {
    let mut s = format!("exit code: {code}\n");
    let stdout = String::from_utf8_lossy(stdout);
    let stderr = String::from_utf8_lossy(stderr);
    if !stdout.is_empty() {
        s += &format!("--- stdout ---\n{stdout}");
        if !stdout.ends_with('\n') {
            s.push('\n');
        }
    }
    if !stderr.is_empty() {
        s += &format!("--- stderr ---\n{stderr}");
        if !stderr.ends_with('\n') {
            s.push('\n');
        }
    }
    if !notes.is_empty() {
        s += "--- sandbox ---\n";
        for n in notes {
            s += &format!("- {n}\n");
        }
    }
    s
}

pub(super) async fn shell(input: &Value, ctx: &ToolCtx) -> ToolOutput {
    let command = match str_arg(input, "command") {
        Ok(c) => c,
        Err(e) => return e,
    };
    let secs = int_arg(input, "timeout_secs").unwrap_or(60).clamp(1, 300);
    match ctx.sandbox.as_ref() {
        Sandbox::Unavailable(r) => unavailable(r),
        Sandbox::Off => run_shell(command, &ctx.workdir, Duration::from_secs(secs)).await,
        Sandbox::Jailed { jail, policy } => {
            let mut p = policy.clone();
            if input.get("privileged").and_then(Value::as_bool) != Some(true) {
                // Least privilege: write paths become read-only, no network.
                let w = std::mem::take(&mut p.write);
                p.read.extend(w);
                p.domains.clear();
            }
            p.cwd = Some(ctx.workdir.clone());
            p.limits.timeout = Duration::from_secs(secs);
            let argv = vec!["bash".to_string(), "-c".to_string(), command.to_string()];
            match jail.run(&p, &argv, Io::Capture).await {
                Ok(r) => {
                    let notes = r.notes(&p);
                    let text = format_exec(&r.exit_code.to_string(), &r.stdout, &r.stderr, &notes);
                    ToolOutput { text, is_error: r.exit_code != 0 || r.timed_out, sandbox: Some(Box::new(sandbox_info(&r))), image: None }
                }
                Err(e) => ToolOutput::err(format!("sandbox error: {e:#}")),
            }
        }
    }
}

/// Unsandboxed shell (only with `[sandbox] enabled = false`).
pub async fn run_shell(command: &str, workdir: &Path, timeout: Duration) -> ToolOutput {
    let child = tokio::process::Command::new("bash")
        .arg("-c")
        .arg(command)
        .current_dir(workdir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn();
    let child = match child {
        Ok(c) => c,
        Err(e) => return ToolOutput::err(format!("failed to start bash: {e}")),
    };
    let pid = child.id();
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(out)) => {
            let code = out.status.code().map_or("killed by signal".to_string(), |c| c.to_string());
            ToolOutput { text: format_exec(&code, &out.stdout, &out.stderr, &[]), is_error: !out.status.success(), sandbox: None, image: None }
        }
        Ok(Err(e)) => ToolOutput::err(format!("command failed: {e}")),
        Err(_) => {
            if let Some(pid) = pid {
                let _ = std::process::Command::new("kill").arg("-KILL").arg(format!("-{pid}")).status();
            }
            ToolOutput::err(format!("command timed out after {}s and was killed", timeout.as_secs()))
        }
    }
}
