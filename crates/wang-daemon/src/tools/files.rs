//! `read_file` (through the jail when the sandbox is on) and `remember` / `recall` (memory).

use super::*;

/// Is `path` inside what the jail shows (declared paths + the read-only system dirs)?
pub(super) fn visible_in(policy: &Policy, path: &Path) -> bool {
    ["/usr", "/etc", "/bin", "/lib", "/lib64", "/sbin"].iter().any(|s| path.starts_with(s))
        || policy.read.iter().chain(&policy.write).chain(&policy.overlay).any(|v| path.starts_with(v))
}

pub(super) async fn read_file(input: &Value, ctx: &ToolCtx) -> ToolOutput {
    let path = match str_arg(input, "path") {
        Ok(p) => resolve(ctx, p),
        Err(e) => return e,
    };
    let offset = int_arg(input, "offset").unwrap_or(1).max(1);
    let limit = int_arg(input, "limit").unwrap_or(0);
    match ctx.sandbox.as_ref() {
        Sandbox::Unavailable(r) => unavailable(r),
        Sandbox::Off => read_file_direct(&path, offset as usize, (limit > 0).then_some(limit as usize)).await,
        Sandbox::Jailed { jail, policy } => {
            if is_hidden(&path, &policy.hide) {
                return ToolOutput::err(format!("{} is hidden by the sandbox (secrets and credentials are never readable)", path.display()));
            }
            if !visible_in(policy, &path) {
                return ToolOutput::err(format!(
                    "{} is outside the sandbox's visible paths; add it to [sandbox] read in the wang config to allow it",
                    path.display()
                ));
            }
            let argv = vec![
                wang_jail::helper::HELPER_PATH.to_string(),
                wang_jail::helper::READ.to_string(),
                path.to_string_lossy().into_owned(),
                offset.to_string(),
                limit.to_string(),
            ];
            let mut p = policy.clone();
            p.domains.clear();
            p.limits.timeout = Duration::from_secs(20);
            match jail.run(&p, &argv, Io::Capture).await {
                Ok(r) => {
                    let info = sandbox_info(&r);
                    let (text, is_error) = if r.exit_code == 0 {
                        (String::from_utf8_lossy(&r.stdout).into_owned(), false)
                    } else {
                        (String::from_utf8_lossy(&r.stderr).trim().to_string(), true)
                    };
                    ToolOutput { text, is_error, sandbox: Some(Box::new(info)), image: None }
                }
                Err(e) => ToolOutput::err(format!("sandbox error: {e:#}")),
            }
        }
    }
}

pub(super) const MAX_READ_BYTES: u64 = 5 * 1024 * 1024;

pub(super) async fn read_file_direct(path: &Path, offset: usize, limit: Option<usize>) -> ToolOutput {
    match tokio::fs::metadata(path).await {
        Ok(m) if m.is_dir() => return ToolOutput::err(format!("{} is a directory; use shell with ls", path.display())),
        Ok(m) if m.len() > MAX_READ_BYTES => {
            return ToolOutput::err(format!("{} is {} bytes (limit {MAX_READ_BYTES}); use shell with head/tail/grep", path.display(), m.len()));
        }
        Ok(_) => {}
        Err(e) => return ToolOutput::err(format!("{}: {e}", path.display())),
    }
    let bytes = match tokio::fs::read(path).await {
        Ok(b) => b,
        Err(e) => return ToolOutput::err(format!("{}: {e}", path.display())),
    };
    if bytes.contains(&0) {
        return ToolOutput::err(format!("{} looks like a binary file", path.display()));
    }
    let text = String::from_utf8_lossy(&bytes);
    if offset == 1 && limit.is_none() {
        return ToolOutput::ok(text.into_owned());
    }
    let total = text.lines().count();
    let selected: Vec<&str> = text.lines().skip(offset - 1).take(limit.unwrap_or(usize::MAX)).collect();
    let end = offset - 1 + selected.len();
    ToolOutput::ok(format!("[lines {offset}-{end} of {total}]\n{}", selected.join("\n")))
}

pub(super) fn memory_tool(name: &str, input: &Value, ctx: &ToolCtx) -> ToolOutput {
    let Some(mem) = &ctx.memory else { return ToolOutput::err("memory is disabled") };
    if name == "remember" {
        let fact = match str_arg(input, "fact") {
            Ok(f) => f,
            Err(e) => return e,
        };
        let date = chrono::Local::now().format("%Y-%m-%d").to_string();
        return match mem.add(fact, &date) {
            Ok(m) => ToolOutput::ok(m),
            Err(e) => ToolOutput::err(format!("{e:#}")),
        };
    }
    let q = match str_arg(input, "query") {
        Ok(q) => q,
        Err(e) => return e,
    };
    let hits = mem.search(q, 8);
    if hits.is_empty() {
        return ToolOutput::ok("no matching facts in memory");
    }
    ToolOutput::ok(hits.iter().map(|(_, f)| format!("- {f}")).collect::<Vec<_>>().join("\n"))
}
