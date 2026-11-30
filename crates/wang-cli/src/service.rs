//! `wang service install`: the systemd user unit that keeps wang running.

use crate::prelude::*;

pub(crate) fn service_install() -> Result<()> {
    let (unit_path, _) = write_service_unit()?;
    println!("wrote {}\n\nStart it with:\n  systemctl --user daemon-reload\n  systemctl --user enable --now wang\n\nLogs:\n  journalctl --user -u wang -f", unit_path.display());
    Ok(())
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
    let dir = dirs_config().join("systemd/user");
    std::fs::create_dir_all(&dir)?;
    let unit_path = dir.join("wang.service");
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
