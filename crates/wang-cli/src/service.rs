//! `wang service`: manage the systemd user unit that keeps wang running.

use std::process::Command;

use crate::prelude::*;

pub(crate) fn service_cmd(action: ServiceAction) -> Result<()> {
    match action {
        ServiceAction::Install => service_install(),
        ServiceAction::Start => service_start(),
        ServiceAction::Stop => service_stop(),
        ServiceAction::Status => service_status(),
        ServiceAction::Uninstall => service_uninstall(),
    }
}

fn service_install() -> Result<()> {
    let (unit_path, _) = write_service_unit()?;
    println!("wrote {}\n\nStart it with:\n  systemctl --user daemon-reload\n  systemctl --user enable --now wang\n\nLogs:\n  journalctl --user -u wang -f", unit_path.display());
    Ok(())
}

fn service_start() -> Result<()> {
    let out = Command::new("systemctl").args(["--user", "start", "wang"]).output().context("running systemctl")?;
    if !out.status.success() {
        bail!("systemctl --user start wang failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    println!("wang service started");
    Ok(())
}

fn service_stop() -> Result<()> {
    let out = Command::new("systemctl").args(["--user", "stop", "wang"]).output().context("running systemctl")?;
    if !out.status.success() {
        bail!("systemctl --user stop wang failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    println!("wang service stopped");
    Ok(())
}

fn format_status(running: bool, stdout: &str) -> String {
    if !running {
        return "stopped".into();
    }
    let pid = stdout
        .lines()
        .find_map(|l| l.trim().strip_prefix("Main PID:"))
        .and_then(|rest| rest.split_whitespace().next())
        .filter(|p| p.chars().all(|c| c.is_ascii_digit()) && *p != "0");
    match pid {
        Some(p) => format!("running (PID {p})"),
        None => "running".into(),
    }
}

fn service_status() -> Result<()> {
    let out = Command::new("systemctl").args(["--user", "status", "wang"]).output().context("running systemctl")?;
    println!("{}", format_status(out.status.success(), &String::from_utf8_lossy(&out.stdout)));
    Ok(())
}

fn service_uninstall() -> Result<()> {
    let _ = Command::new("systemctl").args(["--user", "disable", "--now", "wang"]).output().context("running systemctl")?;
    let path = unit_path();
    if path.exists() {
        std::fs::remove_file(&path)?;
        let _ = Command::new("systemctl").args(["--user", "daemon-reload"]).output();
        println!("uninstalled {}", path.display());
    } else {
        println!("stopped and disabled wang (no unit file at {})", path.display());
    }
    Ok(())
}

fn unit_path() -> PathBuf {
    dirs_config().join("systemd/user/wang.service")
}

/// Write the systemd user unit for this binary. Returns its path and whether it changed.
pub(crate) fn write_service_unit() -> Result<(PathBuf, bool)> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let path = std::env::var("PATH").unwrap_or_default();
    let unit = format!(
        "[Unit]
Description=wang agent daemon
After=network-online.target
Wants=network-online.target

[Service]
ExecStart={exe} run
Restart=on-failure
RestartSec=3
Environment=WANG_LOG=info
Environment=\"PATH={path}\"
# The daemon targets <100 MB; this is a hard ceiling, not the goal.
MemoryMax=256M
NoNewPrivileges=yes

[Install]
WantedBy=default.target
",
        exe = exe.display()
    );
    let unit_path = unit_path();
    if let Some(dir) = unit_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let changed = std::fs::read_to_string(&unit_path).ok().as_deref() != Some(unit.as_str());
    if changed {
        std::fs::write(&unit_path, unit)?;
    }
    Ok((unit_path, changed))
}

pub(crate) fn dirs_config() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_parses_pid_when_running() {
        let sample = "● wang.service - wang agent daemon\n   Active: active (running)\n Main PID: 4821 (wang)\n";
        assert_eq!(format_status(true, sample), "running (PID 4821)");
        assert_eq!(format_status(true, "Active: active (running)\n"), "running");
        assert_eq!(format_status(false, sample), "stopped");
    }
}
