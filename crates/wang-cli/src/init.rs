//! First files (`wang init`) and task feedback (`wang rate`).

use crate::prelude::*;

pub(crate) fn write_new(path: &std::path::Path, contents: &str, mode: u32) -> Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(path, contents)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(true)
}

pub(crate) fn init(cfg_path: &std::path::Path) -> Result<()> {
    for (path, contents, mode) in [
        (cfg_path.to_path_buf(), config::EXAMPLE_CONFIG, 0o644),
        (config::env_path(), config::EXAMPLE_ENV, 0o600),
    ] {
        if write_new(&path, contents, mode)? {
            println!("wrote {}", path.display());
        } else {
            println!("kept existing {}", path.display());
        }
    }
    Ok(())
}

pub(crate) fn rate(task: Option<i64>, good: bool) -> Result<i64> {
    let db = config::db_path();
    let ledger = Ledger::open(&db)?;
    let id = match task {
        Some(id) => id,
        None => ledger.latest_task()?.context("no tasks yet")?,
    };
    if !ledger.set_feedback(id, good)? {
        bail!("no task #{id}");
    }
    let tracer = Tracer::open(&db)?;
    if let Some(root) = tracer.task_root(id)? {
        tracer.annotate(root, json!({"wang.feedback": if good { "good" } else { "bad" }}))?;
    }
    Ok(id)
}
