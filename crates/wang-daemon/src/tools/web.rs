//! `web_fetch`: fetch a page and turn it into text. Runs no code, so it stays in-process, held
//! to a domain allow-list, and refuses private / local addresses (no SSRF into localhost or the LAN).

use super::*;

pub(super) fn check_url_static(web: &WebPolicy, url: &reqwest::Url) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("only http:// and https:// URLs are supported".into());
    }
    let host = url.host_str().ok_or("URL has no host")?;
    let port = url.port_or_known_default().unwrap_or(443);
    if !domain_allowed(&web.domains, host, port) {
        return Err(format!("{host}:{port} is not in web_fetch's allow-list"));
    }
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<std::net::IpAddr>()
        && is_private_ip(ip) && !web.allow_private && !private_allowed(&web.domains, host) {
            return Err(format!("{host} is a private/local address"));
        }
    Ok(())
}

pub(super) const MAX_FETCH_BYTES: usize = 2 * 1024 * 1024;

/// Allow-list + DNS check before fetching (redirects are re-checked by the client's policy).
pub(super) async fn check_url(web: &WebPolicy, url: &reqwest::Url) -> Result<(), String> {
    check_url_static(web, url)?;
    let host = url.host_str().unwrap_or_default();
    let port = url.port_or_known_default().unwrap_or(443);
    if web.allow_private || private_allowed(&web.domains, host) {
        return Ok(());
    }
    let addrs = tokio::net::lookup_host((host.trim_start_matches('[').trim_end_matches(']'), port))
        .await
        .map_err(|e| format!("can't resolve {host}: {e}"))?;
    for a in addrs {
        if is_private_ip(a.ip()) {
            return Err(format!("{host} resolves to a private/local address ({})", a.ip()));
        }
    }
    Ok(())
}

pub(super) async fn web_fetch(input: &Value, ctx: &ToolCtx) -> ToolOutput {
    let url = match str_arg(input, "url") {
        Ok(u) => u,
        Err(e) => return e,
    };
    let parsed = match reqwest::Url::parse(url) {
        Ok(u) => u,
        Err(e) => return ToolOutput::err(format!("bad URL: {e}")),
    };
    if let Err(e) = check_url(&ctx.web, &parsed).await {
        return ToolOutput::err(format!("blocked: {e}"));
    }
    let mut resp = match ctx.http.get(parsed).send().await {
        Ok(r) => r,
        Err(e) => return ToolOutput::err(format!("fetch failed: {e}")),
    };
    let status = resp.status();
    let ctype = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_text = ctype.is_empty()
        || ctype.starts_with("text/")
        || ctype.contains("json")
        || ctype.contains("xml")
        || ctype.contains("javascript");
    if !is_text {
        return ToolOutput::err(format!("HTTP {status}, non-text content-type '{ctype}'"));
    }
    let mut body = Vec::new();
    let mut truncated = false;
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                body.extend_from_slice(&chunk);
                if body.len() > MAX_FETCH_BYTES {
                    body.truncate(MAX_FETCH_BYTES);
                    truncated = true;
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => return ToolOutput::err(format!("reading body failed: {e}")),
        }
    }
    let raw = String::from_utf8_lossy(&body);
    let text = if ctype.contains("html") || (ctype.is_empty() && raw.trim_start().starts_with('<')) {
        html_to_text(&raw)
    } else {
        raw.into_owned()
    };
    let mut out = format!("HTTP {status} {url}\n\n{text}");
    if truncated {
        out += "\n[body truncated at 2 MB]";
    }
    ToolOutput { text: out, is_error: !status.is_success(), sandbox: None, image: None }
}

pub(super) static RE_DROP: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    ["script", "style", "noscript", "svg", "head", "template"]
        .iter()
        .map(|t| Regex::new(&format!(r"(?is)<{t}\b[^>]*>.*?</{t}\s*>")).unwrap())
        .chain([Regex::new(r"(?s)<!--.*?-->").unwrap()])
        .collect()
});

pub(super) static RE_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<(br|/p|/div|/li|/h[1-6]|/tr|/section|/article|/header|/footer|/pre|/blockquote)\b[^>]*>").unwrap()
});

pub(super) static RE_LI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<li\b[^>]*>").unwrap());

pub(super) static RE_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]+>").unwrap());

pub(super) static RE_SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t\u{a0}]+").unwrap());

/// Cheap HTML → text: drop scripts/styles, keep block structure, decode common entities.
pub fn html_to_text(html: &str) -> String {
    let mut s = html.to_string();
    for re in RE_DROP.iter() {
        s = re.replace_all(&s, " ").into_owned();
    }
    s = RE_BLOCK.replace_all(&s, "\n").into_owned();
    s = RE_LI.replace_all(&s, "\n- ").into_owned();
    s = RE_TAG.replace_all(&s, "").into_owned();
    for (ent, ch) in [("&nbsp;", " "), ("&lt;", "<"), ("&gt;", ">"), ("&quot;", "\""), ("&#39;", "'"), ("&#x27;", "'"), ("&amp;", "&")] {
        s = s.replace(ent, ch);
    }
    let mut out = String::with_capacity(s.len() / 2);
    let mut blank = 0;
    for line in s.lines() {
        let line = RE_SPACES.replace_all(line.trim(), " ");
        if line.is_empty() {
            blank += 1;
            if blank == 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank = 0;
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}
