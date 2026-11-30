//! `wang browse` (try the jailed browser) and `wang login` (sign wang's browser in to your sites).

use crate::prelude::*;

pub(crate) async fn browse(cfg: &Config, urls: &[String], part: usize, stats: bool) -> Result<()> {
    let bcfg = cfg.browser.to_cfg()?;
    let jail = wang_jail::Jail::new()?;
    let mut b = wang_browser::Browser::launch(&jail, &bcfg).await?;
    let idle_mb = b.memory_bytes().unwrap_or(0) >> 20;
    if stats {
        eprintln!("browser {} · started in {:.0} ms · {} MiB idle · cap {} MiB", b.version, b.launch_ms, idle_mb, bcfg.memory_bytes >> 20);
        println!("{:>7} {:>9} {:>9} {:>8} {:>6} {:>5} {:>6}  url", "load ms", "html B", "text B", "view B", "×html", "refs", "mem MB");
    }
    for url in urls {
        let t = std::time::Instant::now();
        let opened = b.open(url).await;
        let load_ms = t.elapsed().as_millis();
        if let Err(e) = opened {
            if stats {
                println!("{load_ms:>7} {:>9} {:>9} {:>8} {:>6} {:>5} {:>6}  {url}  ({e:#})", "-", "-", "-", "-", "-", "-");
                continue;
            }
            b.close().await;
            bail!("{url}: {e:#}");
        }
        let v = b.view(200_000).await?;
        if stats {
            let ratio = if v.text.is_empty() { 0.0 } else { v.html_bytes as f64 / v.text.len() as f64 };
            println!(
                "{load_ms:>7} {:>9} {:>9} {:>8} {:>6.1} {:>5} {:>6}  {url}",
                v.html_bytes,
                v.text_bytes,
                v.text.len(),
                ratio,
                v.refs,
                b.memory_bytes().unwrap_or(0) >> 20
            );
        } else {
            let (text, parts) = wang_browser::view_part(&v.text, part, bcfg.view_chars);
            println!("{text}");
            eprintln!(
                "\n[part {}/{parts} · view {} chars (≈{} tokens) · page HTML {} bytes · {} elements]",
                part.min(parts),
                text.len(),
                text.len() / 4,
                v.html_bytes,
                v.refs
            );
        }
    }
    let st = b.close().await;
    if stats {
        eprintln!("peak memory {} MiB", st.usage.peak_memory_bytes.unwrap_or(0) >> 20);
    }
    Ok(())
}

pub(crate) async fn login(cfg: &Config, sites: &[String]) -> Result<()> {
    use wang_browser::logins::LoginSource;
    let Some(logins) = cfg.browser.logins_cfg().filter(|l| matches!(l.source, LoginSource::Jar(_))) else {
        bail!(
            "wang's browser isn't set to keep its own logins. Add this under [browser] in ~/.config/wang/config.toml:\n  logins = \"wang\"\n  login_sites = [\"*\"]"
        );
    };
    println!("Opening a browser window. Sign in to whatever you want wang to use, in as many tabs as you like.");
    println!("When you're done, come back here and press Enter (or just close the window).");
    let done = async {
        let mut line = String::new();
        let _ = tokio::io::BufReader::new(tokio::io::stdin()).read_line(&mut line).await;
    };
    let _ = logins;
    let bcfg = cfg.browser.to_cfg()?;
    let jail = wang_jail::Jail::new()?;
    jail.check().await?;
    let r = wang_browser::login::login_window(&jail, &bcfg, sites, done).await?;
    if r.sites.is_empty() {
        println!("Saved. ({} cookies in wang's login file; no new sites this time.)", r.saved);
    } else {
        println!("Saved. wang's browser is now signed in on: {}", r.sites.join(", "));
    }
    println!(
        "Actions that could act as you there (send, post, buy, delete, buttons) will ask you first.\n\
         New browsers start with these logins; one wang already has open picks them up after it closes (idle timeout)."
    );
    Ok(())
}
