//! `wang mcp add|list|rm|test`: plug MCP servers into wang (like `claude mcp add`).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use wang_daemon::config::{self, Config};
use wang_daemon::mcp_client::{McpClients, ServerCfg, Trust};

#[derive(clap::Subcommand)]
pub enum McpAction {
    /// Plug in a server: `wang mcp add notion --env NOTION_TOKEN=... -- npx -y @notionhq/notion-mcp-server`,
    /// or a remote one: `wang mcp add home --url https://.../mcp --header "Authorization=Bearer ..."`
    Add {
        name: String,
        /// Environment for the server; the value is saved in .env, the config refers to it
        #[arg(long = "env", value_name = "KEY=VALUE")]
        env: Vec<String>,
        /// A remote server (Streamable HTTP) instead of a command
        #[arg(long)]
        url: Option<String>,
        /// HTTP header for a remote server; secret values are saved in .env
        #[arg(long = "header", value_name = "NAME=VALUE")]
        header: Vec<String>,
        /// ask (default): read-only tools free, others ask you · read: only read-only tools · all: never ask
        #[arg(long, default_value = "ask")]
        trust: String,
        /// Run the server outside wang's jail (it then sees your files like any program you run)
        #[arg(long)]
        no_sandbox: bool,
        /// The command and its arguments (after --)
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Plugged-in servers and their tools
    List,
    /// Remove a server
    Rm { name: String },
    /// Connect to one server now and list its tools
    Test { name: String },
}

fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 32 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn split_kv(s: &str) -> Result<(String, String)> {
    let (k, v) = s.split_once('=').with_context(|| format!("expected KEY=VALUE, got {s:?}"))?;
    Ok((k.trim().to_string(), v.to_string()))
}

/// An env/.env-safe key for a header value.
fn header_key(server: &str, header: &str) -> String {
    format!("WANG_MCP_{}_{}", server, header).to_ascii_uppercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect()
}

/// Add or replace `[mcp_servers.<name>]`, keeping the rest of the file (and its comments).
pub fn write_server(text: &str, name: &str, table: toml_edit::Table) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = text.parse().context("config.toml isn't valid TOML")?;
    if !doc.contains_key("mcp_servers") {
        let mut t = toml_edit::Table::new();
        t.set_implicit(true);
        doc["mcp_servers"] = toml_edit::Item::Table(t);
    }
    let servers = doc["mcp_servers"].as_table_mut().context("[mcp_servers] isn't a table")?;
    servers.insert(name, toml_edit::Item::Table(table));
    Ok(doc.to_string())
}

pub fn remove_server(text: &str, name: &str) -> Result<Option<String>> {
    let mut doc: toml_edit::DocumentMut = text.parse().context("config.toml isn't valid TOML")?;
    let Some(servers) = doc.get_mut("mcp_servers").and_then(|i| i.as_table_mut()) else { return Ok(None) };
    if servers.remove(name).is_none() {
        return Ok(None);
    }
    Ok(Some(doc.to_string()))
}

fn sandbox_jail() -> Option<std::sync::Arc<wang_jail::Jail>> {
    let j = wang_jail::Jail::new().ok()?;
    Some(std::sync::Arc::new(j))
}

async fn connect_one(name: &str, cfg: &ServerCfg) -> McpClients {
    let mut m = BTreeMap::new();
    m.insert(name.to_string(), cfg.clone());
    McpClients::connect_all(&m, if cfg.sandbox { sandbox_jail() } else { None }, Duration::from_secs(60)).await
}

fn print_tools(m: &McpClients) {
    for s in &m.servers {
        println!("  ✓ {} tool(s):", s.tools.len());
        for t in &s.tools {
            println!("    {} {:<28} {}", if t.read_only { "·" } else { "*" }, t.name, t.description.lines().next().unwrap_or("").chars().take(70).collect::<String>());
        }
        println!("    (* = changes something: asks you first unless trust = \"all\")");
    }
    for (_, e) in &m.failed {
        println!("  ✗ couldn't connect: {e}");
    }
}

fn restart_hint() {
    let running = std::process::Command::new("systemctl").args(["--user", "is-active", "--quiet", "wang"]).status().is_ok_and(|s| s.success());
    if running {
        println!("Restart wang to use it: systemctl --user restart wang");
    } else {
        println!("It's used the next time wang starts.");
    }
}

pub async fn run(cfg_path: &Path, action: McpAction) -> Result<()> {
    config::load_env();
    match action {
        McpAction::Add { name, env, url, header, trust, no_sandbox, command } => {
            if !valid_name(&name) {
                bail!("server names are letters, digits, - and _ (e.g. notion)");
            }
            let trust_v = match trust.as_str() {
                "ask" => Trust::Ask,
                "read" => Trust::Read,
                "all" => Trust::All,
                t => bail!("--trust is ask, read or all (not {t:?})"),
            };
            let mut t = toml_edit::Table::new();
            let mut cfg = ServerCfg { trust: trust_v, sandbox: !no_sandbox, ..Default::default() };
            match (&url, command.split_first()) {
                (Some(u), None) => {
                    if !(u.starts_with("https://") || u.starts_with("http://")) {
                        bail!("--url must be http(s)");
                    }
                    t["url"] = toml_edit::value(u.as_str());
                    cfg.url = Some(u.clone());
                    let mut h = toml_edit::InlineTable::new();
                    for kv in &header {
                        let (k, v) = split_kv(kv)?;
                        let key = header_key(&name, &k);
                        crate::setup::set_env(&key, &v)?;
                        // SAFETY: CLI command, before anything else runs.
                        unsafe { std::env::set_var(&key, &v) };
                        let r = format!("${{{key}}}");
                        h.insert(&k, r.as_str().into());
                        cfg.headers.insert(k, r);
                    }
                    if !h.is_empty() {
                        t["headers"] = toml_edit::value(h);
                    }
                }
                (None, Some((cmd, args))) => {
                    t["command"] = toml_edit::value(cmd.as_str());
                    let mut a = toml_edit::Array::new();
                    for x in args {
                        a.push(x.as_str());
                    }
                    t["args"] = toml_edit::value(a);
                    cfg.command = Some(cmd.clone());
                    cfg.args = args.to_vec();
                }
                (Some(_), Some(_)) => bail!("give either --url or a command after --, not both"),
                (None, None) => bail!("give the server's command after -- (e.g. wang mcp add {name} -- npx -y <package>) or --url"),
            }
            if !env.is_empty() {
                let mut e = toml_edit::InlineTable::new();
                for kv in &env {
                    let (k, v) = split_kv(kv)?;
                    if v.starts_with("${") {
                        e.insert(&k, v.as_str().into());
                        cfg.env.insert(k, v);
                        continue;
                    }
                    crate::setup::set_env(&k, &v)?;
                    // SAFETY: CLI command, before anything else runs.
                    unsafe { std::env::set_var(&k, &v) };
                    let r = format!("${{{k}}}");
                    e.insert(&k, r.as_str().into());
                    cfg.env.insert(k, r);
                }
                t["env"] = toml_edit::value(e);
            }
            if trust_v != Trust::Ask {
                t["trust"] = toml_edit::value(trust.as_str());
            }
            if no_sandbox {
                t["sandbox"] = toml_edit::value(false);
            }
            println!("Connecting to {name}...");
            let m = connect_one(&name, &cfg).await;
            print_tools(&m);
            if !m.failed.is_empty() {
                bail!("not added: fix the command (or try --no-sandbox if it needs more than your home read-only), then add again");
            }
            let text = std::fs::read_to_string(cfg_path).unwrap_or_default();
            let new = write_server(&text, &name, t)?;
            let tmp = cfg_path.with_extension("toml.wang-tmp");
            std::fs::write(&tmp, new)?;
            std::fs::rename(&tmp, cfg_path)?;
            println!("Added [mcp_servers.{name}] to {}{}.", cfg_path.display(), if env.is_empty() && header.is_empty() { String::new() } else { format!(" (secrets in {})", config::env_path().display()) });
            if no_sandbox {
                println!("Note: --no-sandbox means this server runs like any program you start, with access to your files.");
            }
            restart_hint();
        }
        McpAction::List => {
            let cfg = Config::load(cfg_path)?;
            if cfg.mcp_servers.is_empty() {
                println!("No MCP servers plugged in. Add one: wang mcp add <name> -- <command>");
            }
            for (n, c) in &cfg.mcp_servers {
                let what = c.url.clone().unwrap_or_else(|| format!("{} {}", c.command.as_deref().unwrap_or("?"), c.args.join(" ")));
                println!("{n:<16} {what}  (trust {:?}{}{})", c.trust, if c.sandbox && c.url.is_none() { ", sandboxed" } else { "" }, if c.enabled { "" } else { ", disabled" });
            }
        }
        McpAction::Rm { name } => {
            let text = std::fs::read_to_string(cfg_path)?;
            match remove_server(&text, &name)? {
                Some(new) => {
                    std::fs::write(cfg_path, new)?;
                    println!("Removed {name}.");
                    restart_hint();
                }
                None => bail!("no MCP server named {name}"),
            }
        }
        McpAction::Test { name } => {
            let cfg = Config::load(cfg_path)?;
            let c = cfg.mcp_servers.get(&name).with_context(|| format!("no MCP server named {name} (wang mcp list)"))?;
            let m = connect_one(&name, c).await;
            print_tools(&m);
            if !m.failed.is_empty() {
                bail!("{name} didn't connect");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_edits_keep_comments() {
        let cfg = "# mine\n[model]\nprovider = \"claude-code\"   # brain\n";
        let mut t = toml_edit::Table::new();
        t["command"] = toml_edit::value("npx");
        let mut a = toml_edit::Array::new();
        a.push("-y");
        a.push("@notionhq/notion-mcp-server");
        t["args"] = toml_edit::value(a);
        let mut e = toml_edit::InlineTable::new();
        e.insert("NOTION_TOKEN", "${NOTION_TOKEN}".into());
        t["env"] = toml_edit::value(e);
        let out = write_server(cfg, "notion", t).unwrap();
        assert!(out.contains("# mine") && out.contains("# brain"), "{out}");
        let c: Config = toml::from_str(&out).unwrap();
        let n = &c.mcp_servers["notion"];
        assert_eq!(n.command.as_deref(), Some("npx"));
        assert_eq!(n.args, ["-y", "@notionhq/notion-mcp-server"]);
        assert_eq!(n.env["NOTION_TOKEN"], "${NOTION_TOKEN}");
        assert!(n.sandbox && n.trust == Trust::Ask, "safe defaults");
        assert!(!out.contains("secret"), "no values in config");
        let gone = remove_server(&out, "notion").unwrap().unwrap();
        assert!(toml::from_str::<Config>(&gone).unwrap().mcp_servers.is_empty());
        assert!(remove_server(&gone, "notion").unwrap().is_none());
        assert_eq!(header_key("home", "Authorization"), "WANG_MCP_HOME_AUTHORIZATION");
    }
}
