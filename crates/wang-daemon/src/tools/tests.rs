use super::*;

#[test]
fn html_strip() {
    let h = "<html><head><title>x</title><style>a{}</style></head><body><h1>Hi</h1><script>evil()</script><p>a &amp; b</p><ul><li>one</li><li>two</li></ul></body></html>";
    let t = html_to_text(h);
    assert!(t.contains("Hi"));
    assert!(t.contains("a & b"));
    assert!(t.contains("- one"));
    assert!(!t.contains("evil"));
    assert!(!t.contains("a{}"));
}

#[tokio::test(flavor = "current_thread")]
async fn shell_runs_and_times_out_unsandboxed() {
    let dir = std::env::temp_dir();
    let ok = run_shell("echo hi; echo err >&2; exit 3", &dir, Duration::from_secs(5)).await;
    assert!(ok.is_error);
    assert!(ok.text.contains("exit code: 3"));
    assert!(ok.text.contains("hi"));
    assert!(ok.text.contains("err"));
    let slow = run_shell("sleep 30", &dir, Duration::from_secs(1)).await;
    assert!(slow.is_error);
    assert!(slow.text.contains("timed out"));
}

#[tokio::test(flavor = "current_thread")]
async fn read_file_paging_unsandboxed() {
    let dir = std::env::temp_dir().join(format!("wang-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("f.txt"), "a\nb\nc\nd\n").unwrap();
    let ctx = ToolCtx::new(dir.clone());
    let out = run("read_file", &json!({"path": "f.txt", "offset": 2, "limit": 2}), &ctx).await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(out.text, "[lines 2-3 of 4]\nb\nc");
    assert!(run("read_file", &json!({}), &ctx).await.is_error);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn unavailable_sandbox_fails_closed() {
    let ctx = ToolCtx::with(std::env::temp_dir(), Sandbox::Unavailable("bwrap missing".into()), WebPolicy::default());
    let out = run("shell", &json!({"command": "echo should-not-run"}), &ctx).await;
    assert!(out.is_error);
    assert!(out.text.contains("sandbox unavailable"));
    assert!(!out.text.contains("should-not-run"));
}

#[tokio::test(flavor = "current_thread")]
async fn web_policy_blocks_local_and_unlisted() {
    let ctx = ToolCtx::with(std::env::temp_dir(), Sandbox::Off, WebPolicy::default());
    for url in ["http://127.0.0.1:8080/", "http://localhost/", "http://[::1]/", "http://192.168.1.1/", "http://100.100.100.100/", "file:///etc/passwd"] {
        let out = run("web_fetch", &json!({"url": url}), &ctx).await;
        assert!(out.is_error && (out.text.contains("blocked") || out.text.contains("supported")), "{url}: {}", out.text);
    }
    let ctx = ToolCtx::with(std::env::temp_dir(), Sandbox::Off, WebPolicy { domains: vec!["example.com".into()], allow_private: false });
    let out = run("web_fetch", &json!({"url": "https://evil.example.org/"}), &ctx).await;
    assert!(out.text.contains("not in web_fetch's allow-list"), "{}", out.text);
}

#[test]
fn resolve_normalizes_dotdot() {
    let ctx = ToolCtx::new(PathBuf::from("/home/u/work"));
    assert_eq!(resolve(&ctx, "../.ssh/id_rsa"), PathBuf::from("/home/u/.ssh/id_rsa"));
}

/// Real sandbox, when this machine supports it (skipped otherwise).
#[tokio::test(flavor = "current_thread")]
async fn sandboxed_tools() {
    // The test harness can't act as the in-jail helper; use the built `jail` binary.
    let helper = std::env::current_exe().unwrap().parent().unwrap().parent().unwrap().join("jail");
    let jail = match Jail::with_helper(helper.clone()) {
        Ok(j) if helper.exists() && j.check().await.is_ok() => Arc::new(j),
        _ => {
            eprintln!("skipping: sandbox or {} not available", helper.display());
            return;
        }
    };
    let dir = std::env::temp_dir().join(format!("wang-sbx-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("secret")).unwrap();
    std::fs::write(dir.join("notes.txt"), "line1\nline2\n").unwrap();
    std::fs::write(dir.join("secret/key"), "SECRET").unwrap();
    let policy = Policy { read: vec![dir.clone()], hide: vec![dir.join("secret")], ..Default::default() };
    let ctx = ToolCtx::with(dir.clone(), Sandbox::Jailed { jail, policy }, WebPolicy::default());

    let r = run("read_file", &json!({"path": "notes.txt", "offset": 2, "limit": 1}), &ctx).await;
    assert_eq!(r.text, "[lines 2-2 of 2]\nline2", "{r:?}");
    assert!(r.sandbox.is_some());
    let r = run("read_file", &json!({"path": "secret/key"}), &ctx).await;
    assert!(r.is_error && r.text.contains("hidden"), "{r:?}");
    let r = run("read_file", &json!({"path": "/var/log/syslog"}), &ctx).await;
    assert!(r.is_error && r.text.contains("outside the sandbox"), "{r:?}");

    let r = run("shell", &json!({"command": "cat notes.txt; cat secret/key; echo x > notes.txt"}), &ctx).await;
    assert!(r.text.contains("line1"), "{}", r.text);
    assert!(!r.text.contains("SECRET"), "{}", r.text);
    assert!(r.text.contains("Read-only file system"), "{}", r.text);
    assert!(r.sandbox.as_ref().unwrap().setup_ms.is_some());
    let r = run("shell", &json!({"command": "sleep 5", "timeout_secs": 1}), &ctx).await;
    assert!(r.is_error && r.text.contains("time limit"), "{}", r.text);
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test(flavor = "current_thread")]
async fn memory_tools_and_approval_rules() {
    let p = std::env::temp_dir().join(format!("wang-memtool-{}.md", std::process::id()));
    let _ = std::fs::remove_file(&p);
    let ctx = ToolCtx::new(std::env::temp_dir()).with_memory(Some(Arc::new(crate::memory::Memory::new(p.clone()))));
    assert!(run("remember", &json!({"fact": "Hung's bike is a blue Brompton"}), &ctx).await.text.starts_with("remembered"));
    assert!(run("recall", &json!({"query": "bike"}), &ctx).await.text.contains("Brompton"));
    std::fs::remove_file(p).ok();
    // sandbox off: every shell call needs approval
    assert!(ctx.needs_approval("shell", &json!({"command": "ls"})));
    assert!(!ctx.needs_approval("read_file", &json!({"path": "x"})));
}

#[test]
fn definitions_have_schemas() {
    for d in definitions() {
        assert!(d["name"].is_string());
        assert_eq!(d["input_schema"]["type"], "object");
    }
}

/// A sign-up form end to end in the real jailed Chrome: filling in is free, uploading a
/// file asks and works (through a styled button over a hidden input), Register asks and
/// shows the filled form with the password masked, secrets can't be uploaded.
#[tokio::test(flavor = "current_thread")]
async fn sign_up_form_in_the_jail() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let helper = std::env::current_exe().unwrap().parent().unwrap().parent().unwrap().join("jail");
    let jail = match Jail::with_helper(helper.clone()) {
        Ok(j) if helper.exists() && wang_browser::find_chrome().is_ok() && j.check().await.is_ok() => Arc::new(j),
        _ => {
            eprintln!("skipping: sandbox, {} or Chrome not available", helper.display());
            return;
        }
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = l.accept().await else { return };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let path = String::from_utf8_lossy(&buf[..n]).split(' ').nth(1).unwrap_or("/").to_string();
                let body = if path.starts_with("/done") {
                    "<title>Thanks</title><h1>Registered</h1>".to_string()
                } else {
                    "<title>Sign up</title><h1>HackFest 2027</h1><form action=/done>\
<label>Full name <input name=name></label><label>Email <input name=email type=email></label>\
<label>Password <input name=pw type=password></label>\
<label class=up style='border:1px solid;padding:4px'>Upload resume<input type=file name=cv style='display:none'></label><p id=chosen>no file</p>\
<label><input type=checkbox name=coc> I agree to the code of conduct</label>\
<button>Register</button></form>\
<script>document.querySelector('input[type=file]').addEventListener('change',e=>{document.getElementById('chosen').textContent='chosen: '+e.target.files[0].name})</script>"
                        .to_string()
                };
                let r = format!("HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                let _ = sock.write_all(r.as_bytes()).await;
            });
        }
    });
    let cfg = wang_browser::BrowserCfg { domains: vec![format!("127.0.0.1:{port}")], min_free_bytes: 0, ..Default::default() };
    let pool = wang_browser::Pool::new(jail, cfg);
    let ctx = ToolCtx::new(std::env::temp_dir()).with_browser(Some(pool.clone()));
    let page = run_in("browser", &json!({"action": "open", "url": format!("http://127.0.0.1:{port}/")}), &ctx, "su").await;
    assert!(!page.is_error, "{}", page.text);
    let refn = |text: &str, label: &str| -> u64 {
        text.split('[').filter_map(|c| {
            let (n, rest) = c.split_once(' ')?;
            rest.split(']').next()?.contains(label).then(|| n.parse().ok()).flatten()
        }).next().unwrap_or_else(|| panic!("no [{label}] in\n{text}"))
    };
    let v = page.text.clone();
    for (label, value) in [("Full name", "Hung Nguyen"), ("Email", "hung@example.com"), ("Password", "hunter22")] {
        let input = json!({"action": "type", "ref": refn(&v, label), "text": value});
        assert_eq!(ctx.approval_reason("browser", &input, "su").await, None, "filling {label} is free");
        assert!(!run_in("browser", &input, &ctx, "su").await.is_error);
    }
    // Upload through the styled button.
    let cv = std::env::temp_dir().join(format!("wang-cv-{}.pdf", std::process::id()));
    std::fs::write(&cv, b"%PDF-1.4 fake resume").unwrap();
    let up = json!({"action": "upload", "ref": refn(&v, "file upload"), "path": cv.to_str().unwrap()});
    assert!(v.contains("file upload \"Upload resume\" = no file"), "{v}");
    let why = ctx.approval_reason("browser", &up, "su").await.expect("uploading asks");
    assert!(why.contains("uploading") && why.contains("wang-cv-") && why.contains(&format!("127.0.0.1:{port}")), "{why}");
    let r = run_in("browser", &up, &ctx, "su").await;
    assert!(!r.is_error, "{}", r.text);
    assert!(r.text.contains("attached wang-cv-") && r.text.contains("chosen: wang-cv-"), "{}", r.text);
    // Ticking "I agree" doesn't ask; Register does, showing the whole form.
    let agree = json!({"action": "click", "ref": refn(&r.text, "I agree")});
    assert_eq!(ctx.approval_reason("browser", &agree, "su").await, None);
    let r = run_in("browser", &agree, &ctx, "su").await;
    let reg = json!({"action": "click", "ref": refn(&r.text, "Register")});
    let why = ctx.approval_reason("browser", &reg, "su").await.expect("Register asks");
    assert!(why.contains("Register") && why.contains("Full name: Hung Nguyen") && why.contains("Email: hung@example.com"), "{why}");
    assert!(why.contains("••••") && !why.contains("hunter22"), "password masked: {why}");
    assert!(why.contains("wang-cv-") && why.contains("☑"), "{why}");
    // Secrets and missing files are refused.
    let home = dirs::home_dir().unwrap();
    for p in [home.join(".ssh/id_ed25519"), home.join(".config/wang/.env"), PathBuf::from("/nope/missing.pdf")] {
        let bad = json!({"action": "upload", "ref": 1, "path": p.to_str().unwrap()});
        assert_eq!(ctx.approval_reason("browser", &bad, "su").await, None, "nothing to approve");
        let r = run_in("browser", &bad, &ctx, "su").await;
        assert!(r.is_error, "{}: {}", p.display(), r.text);
    }
    std::fs::remove_file(&cv).ok();
    pool.shutdown().await;
}

/// The browser tool end to end: real Chrome in the real jail, driven through the tool API
/// the agent uses (skipped without a sandbox, the `jail` helper or a Chrome).
#[tokio::test(flavor = "current_thread")]
async fn browser_tool_in_the_jail() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let helper = std::env::current_exe().unwrap().parent().unwrap().parent().unwrap().join("jail");
    let jail = match Jail::with_helper(helper.clone()) {
        Ok(j) if helper.exists() && wang_browser::find_chrome().is_ok() && j.check().await.is_ok() => Arc::new(j),
        _ => {
            eprintln!("skipping: sandbox, {} or Chrome not available", helper.display());
            return;
        }
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = l.accept().await else { return };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let path = String::from_utf8_lossy(&buf[..n]).split(' ').nth(1).unwrap_or("/").to_string();
                let body = if path.starts_with("/find") {
                    format!("<title>Found</title><h1>You searched {}</h1>", path.split("q=").nth(1).unwrap_or(""))
                } else {
                    let rows: String = (0..400).map(|i| format!("<p>filler paragraph {i} to make the page long</p>")).collect();
                    format!("<title>Start</title><form action=/find><input name=q aria-label=Query><button>Find</button></form>{rows}")
                };
                let r = format!("HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                let _ = sock.write_all(r.as_bytes()).await;
            });
        }
    });
    let cfg = wang_browser::BrowserCfg { domains: vec![format!("127.0.0.1:{port}")], view_chars: 2_000, min_free_bytes: 0, ..Default::default() };
    let pool = wang_browser::Pool::new(jail, cfg);
    let ctx = ToolCtx::new(std::env::temp_dir()).with_browser(Some(pool.clone()));
    assert!(definitions_for(&ctx).iter().any(|d| d["name"] == "browser"));
    assert!(!definitions_for(&ToolCtx::new(std::env::temp_dir())).iter().any(|d| d["name"] == "browser"));

    let r = run_in("browser", &json!({"action": "open", "url": format!("http://127.0.0.1:{port}/")}), &ctx, "s1").await;
    assert!(!r.is_error, "{}", r.text);
    assert!(r.text.starts_with("Start\nhttp://127.0.0.1:") && r.text.contains("[1 input text \"Query\"]"), "{}", r.text);
    assert!(r.text.contains("[part 1 of ") && r.text.len() < 2_300, "long pages come in parts: {}", r.text.len());
    let r2 = run_in("browser", &json!({"action": "view", "part": 2}), &ctx, "s1").await;
    assert!(r2.text.contains("[part 2 of ") && !r2.text.contains("[1 input"), "{}", r2.text);
    let r = run_in("browser", &json!({"action": "type", "ref": 1, "text": "tea", "submit": true}), &ctx, "s1").await;
    assert!(r.text.contains("# You searched tea"), "{}", r.text);
    // Another conversation gets its own browser, on its own page.
    let other = run_in("browser", &json!({"action": "view"}), &ctx, "s2").await;
    assert!(other.text.contains("about:blank"), "{}", other.text);
    // Errors are explained.
    let r = run_in("browser", &json!({"action": "click"}), &ctx, "s1").await;
    assert!(r.is_error && r.text.contains("needs 'ref'"), "{}", r.text);
    let r = run_in("browser", &json!({"action": "open", "url": "file:///etc/passwd"}), &ctx, "s1").await;
    assert!(r.is_error && r.text.contains("only http"), "{}", r.text);
    assert_eq!(detail("browser", &json!({"action": "type", "ref": 3, "text": "hi"})), "type [3] \"hi\"");
    pool.shutdown().await;
}

/// The vm tool through the API the agent uses (skipped without `wang vm setup`).
#[tokio::test(flavor = "current_thread")]
async fn vm_tool_run_checkpoint_try() {
    let helper = std::env::current_exe().unwrap().parent().unwrap().parent().unwrap().join("jail");
    let cfg = wang_vm::VmCfg::default();
    let (Ok(assets), true) = (wang_vm::Assets::find(None), helper.exists()) else {
        eprintln!("skipping: needs `wang vm setup` and {}", helper.display());
        return;
    };
    if assets.base(&cfg).is_none() {
        return;
    }
    let jail = Arc::new(Jail::with_helper(helper).unwrap());
    let vms = wang_vm::Sessions::new(jail, assets, cfg, 4);
    let ctx = ToolCtx::new(std::env::temp_dir()).with_vm(Some(vms.clone()));
    assert!(definitions_for(&ctx).iter().any(|d| d["name"] == "vm"));

    let r = run_in("vm", &json!({"action": "run", "command": "echo hi > /work/x; python3 -c 'print(2+2)'"}), &ctx, "t").await;
    assert!(!r.is_error && r.text.contains("exit code: 0") && r.text.contains("4"), "{}", r.text);
    let r = run_in("vm", &json!({"action": "run", "command": "exit 3"}), &ctx, "t").await;
    assert!(r.is_error && r.text.contains("exit code: 3"), "{}", r.text);
    assert!(!run_in("vm", &json!({"action": "checkpoint"}), &ctx, "t").await.is_error);
    let r = run_in("vm", &json!({"action": "try", "commands": ["echo 1 > s", "echo 7 > s", "echo 4 > s"], "score": "cat s"}), &ctx, "t").await;
    assert!(r.text.contains("## [2] echo 7 > s ← kept") && r.text.contains("continues from alternative [2]"), "{}", r.text);
    let r = run_in("vm", &json!({"action": "run", "command": "cat s x"}), &ctx, "t").await;
    assert!(r.text.contains("7\nhi"), "{}", r.text);
    assert!(run_in("vm", &json!({"action": "rollback"}), &ctx, "t").await.text.contains("rolled back"));
    let r = run_in("vm", &json!({"action": "run", "command": "cat s"}), &ctx, "t").await;
    assert!(r.is_error, "rollback should drop s: {}", r.text);
    assert!(run_in("vm", &json!({"action": "try", "commands": ["true"]}), &ctx, "t").await.text.contains("at least two"));
    assert_eq!(detail("vm", &json!({"action": "try", "commands": ["a", "b"]})), "try 2 alternatives");
    vms.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn schedule_tool_add_list_remove() {
    let store = Arc::new(crate::schedule::Store::in_memory().unwrap());
    let ctx = ToolCtx::new(std::env::temp_dir()).with_schedules(Some(store.clone()));
    assert!(definitions_for(&ctx).iter().any(|d| d["name"] == "schedule"));
    let r = run_in("schedule", &json!({"action": "add", "when": "every weekday at 8am", "task": "summarize top HN posts"}), &ctx, "tg-7").await;
    assert!(!r.is_error && r.text.contains("Scheduled #1: weekdays at 08:00") && r.text.contains("this Telegram chat"), "{}", r.text);
    let r = run_in("schedule", &json!({"action": "add", "when": "whenever", "task": "x"}), &ctx, "tg-7").await;
    assert!(r.is_error && r.text.contains("every day at 8:00"), "{}", r.text);
    // Another conversation can't see or remove it.
    assert!(run_in("schedule", &json!({"action": "list"}), &ctx, "cli").await.text.contains("No scheduled tasks"));
    assert!(run_in("schedule", &json!({"action": "remove", "id": 1}), &ctx, "cli").await.text.contains("No schedule #1"));
    assert!(run_in("schedule", &json!({"action": "list"}), &ctx, "tg-7").await.text.contains("summarize top HN posts"));
    assert!(run_in("schedule", &json!({"action": "remove", "id": 1}), &ctx, "tg-7").await.text.contains("Removed"));
    assert_eq!(detail("schedule", &json!({"action": "add", "when": "in 2h", "task": "stretch"})), "add in 2h stretch");
}
