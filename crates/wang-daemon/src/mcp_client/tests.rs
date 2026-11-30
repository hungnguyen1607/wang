use super::*;

/// A tiny MCP server over stdio: two pages of tools (one read-only), text/image/error results,
/// a tool that makes it exit (to test restarts) and one that hangs (to test timeouts).
const FAKE: &str = r#"
import json, sys, time
def out(v): print(json.dumps(v), flush=True)
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    i, meth, p = m["id"], m.get("method"), m.get("params", {})
    if meth == "initialize":
        out({"jsonrpc": "2.0", "id": i, "result": {"protocolVersion": p["protocolVersion"], "capabilities": {"tools": {}}, "serverInfo": {"name": "fake"}}})
    elif meth == "tools/list":
        if not p.get("cursor"):
            out({"jsonrpc": "2.0", "id": i, "result": {"tools": [
                {"name": "search", "description": "Search notes", "inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}}, "annotations": {"readOnlyHint": True}},
                {"name": "add.note", "description": "Add a note", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}], "nextCursor": "p2"}})
        else:
            out({"jsonrpc": "2.0", "id": i, "result": {"tools": [{"name": "crash", "description": "exits"}, {"name": "hang", "description": "never answers"}]}})
    elif meth == "tools/call":
        n, a = p["name"], p.get("arguments", {})
        if n == "search":
            out({"jsonrpc": "2.0", "id": i, "result": {"content": [{"type": "text", "text": "found: " + a.get("q", "")}, {"type": "image", "data": "iVBORfake", "mimeType": "image/png"}]}})
        elif n == "add.note":
            out({"jsonrpc": "2.0", "id": i, "result": {"content": [{"type": "text", "text": "no permission"}], "isError": True}})
        elif n == "crash":
            sys.exit(0)
        elif n == "hang":
            time.sleep(30)
"#;

fn fake_cfg(dir: &std::path::Path, trust: Trust) -> ServerCfg {
    let script = dir.join("fake_mcp.py");
    std::fs::write(&script, FAKE).unwrap();
    ServerCfg { command: Some("python3".into()), args: vec!["-I".into(), script.to_string_lossy().into_owned()], trust, sandbox: false, timeout: "3s".into(), ..Default::default() }
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("wang-mcpc-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn names_and_env() {
    assert_eq!(tool_name("notion", "search"), "notion__search");
    assert_eq!(tool_name("my server", "add.note"), "my_server__add_note");
    assert!(tool_name("x", &"y".repeat(100)).len() <= 64);
    // SAFETY: test-only, single-threaded at this point.
    unsafe { std::env::set_var("WANG_TEST_TOKEN", "s3cret") };
    assert_eq!(expand("Bearer ${WANG_TEST_TOKEN}"), "Bearer s3cret");
    assert_eq!(expand("${WANG_NOT_SET_XYZ}x"), "x");
    assert_eq!(expand("no vars ${unclosed"), "no vars ${unclosed");
}

#[test]
fn results_and_sse() {
    let (t, e, img) = render_result(&json!({"content": [{"type": "text", "text": "a"}, {"type": "resource_link", "name": "doc", "uri": "file:///x"}, {"type": "image", "data": "QUJD", "mimeType": "image/png"}]}));
    assert_eq!(t, "a\n[link doc: file:///x]\n[image attached]");
    assert!(!e);
    assert_eq!(img.as_deref(), Some("QUJD"));
    let (t, e, _) = render_result(&json!({"structuredContent": {"n": 1}, "isError": true}));
    assert_eq!((t.as_str(), e), ("{\"n\":1}", true));
    let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\n";
    let sse = format!("{sse}data: \"result\":{{\"ok\":1}}}}\n\n");
    assert_eq!(parse_http_reply("text/event-stream", &sse, 7).unwrap()["result"]["ok"], 1);
    assert!(parse_http_reply("text/event-stream", &sse, 8).is_none());
    assert_eq!(parse_http_reply("application/json", r#"{"id":1,"result":{}}"#, 1).unwrap()["id"], 1);
}

#[tokio::test(flavor = "current_thread")]
async fn stdio_server_tools_calls_trust_restart_timeout() {
    if crate::brain::which("python3").is_none() {
        return;
    }
    let dir = tmp("stdio");
    let mut cfgs = BTreeMap::new();
    cfgs.insert("fake".to_string(), fake_cfg(&dir, Trust::Ask));
    cfgs.insert("broken".to_string(), ServerCfg { command: Some("/nonexistent/server".into()), sandbox: false, ..Default::default() });
    let m = McpClients::connect_all(&cfgs, None, Duration::from_secs(10)).await;
    assert_eq!(m.failed.len(), 1, "a broken server is skipped, the rest work");
    let names: Vec<String> = m.definitions().iter().map(|d| d["name"].as_str().unwrap().to_string()).collect();
    assert_eq!(names, ["fake__search", "fake__add_note", "fake__crash", "fake__hang"], "both pages listed");
    assert!(m.definitions()[0]["description"].as_str().unwrap().starts_with("[fake via MCP] Search notes"));

    // Read-only is free; the rest ask.
    assert_eq!(m.approval_reason("fake__search", &json!({"q": "x"})), None);
    assert!(m.approval_reason("fake__add_note", &json!({"text": "hi"})).unwrap().starts_with("fake: add.note"));

    let (text, err, img) = m.call("fake__search", &json!({"q": "visa"})).await.unwrap();
    assert_eq!((text.as_str(), err, img.as_deref()), ("found: visa\n[image attached]", false, Some("iVBORfake")));
    let (text, err, _) = m.call("fake__add_note", &json!({"text": "hi"})).await.unwrap();
    assert!(err && text == "no permission");

    // The server exits: the next call starts it again.
    assert!(m.call("fake__crash", &json!({})).await.is_err());
    assert_eq!(m.call("fake__search", &json!({"q": "back"})).await.unwrap().0, "found: back\n[image attached]");

    // A hang times out.
    let e = m.call("fake__hang", &json!({})).await.unwrap_err();
    assert!(format!("{e}").contains("no answer within 3s"), "{e}");

    // Through wang's tool layer (what the agent uses).
    let ctx = crate::tools::ToolCtx::new(std::env::temp_dir()).with_mcp(Some(Arc::new(m)));
    assert!(crate::tools::definitions_for(&ctx).iter().any(|d| d["name"] == "fake__search"));
    let out = crate::tools::run_in("fake__search", &json!({"q": "tea"}), &ctx, "s").await;
    assert!(!out.is_error && out.text.starts_with("found: tea") && out.image.is_some());
    assert!(ctx.approval_reason("fake__add_note", &json!({"text": "x"}), "s").await.is_some());
    assert_eq!(crate::tools::detail("fake__search", &json!({"q": "tea"})), "fake search: tea");

    // trust = read hides write tools; trust = all asks nothing.
    let mut c2 = BTreeMap::new();
    c2.insert("ro".to_string(), fake_cfg(&dir, Trust::Read));
    c2.insert("yolo".to_string(), fake_cfg(&dir, Trust::All));
    let m2 = McpClients::connect_all(&c2, None, Duration::from_secs(10)).await;
    let names: Vec<String> = m2.definitions().iter().map(|d| d["name"].as_str().unwrap().to_string()).collect();
    assert!(names.contains(&"ro__search".into()) && !names.contains(&"ro__add_note".into()));
    assert_eq!(m2.approval_reason("yolo__add_note", &json!({})), None);
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test(flavor = "current_thread")]
async fn http_server_with_sse_and_session() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let seen_session = Arc::new(std::sync::Mutex::new(vec![]));
    let ss = seen_session.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = l.accept().await else { return };
            let ss = ss.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16384];
                let mut n = 0;
                // Read headers + body.
                loop {
                    let k = sock.read(&mut buf[n..]).await.unwrap_or(0);
                    if k == 0 {
                        break;
                    }
                    n += k;
                    let s = String::from_utf8_lossy(&buf[..n]);
                    if let Some(he) = s.find("\r\n\r\n") {
                        let len: usize = s[..he].lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap())).unwrap_or(0);
                        if n >= he + 4 + len {
                            break;
                        }
                    }
                }
                let s = String::from_utf8_lossy(&buf[..n]).to_string();
                let (head, body) = s.split_once("\r\n\r\n").unwrap();
                ss.lock().unwrap().push(head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("mcp-session-id:").map(|v| v.trim().to_string())));
                let auth_ok = head.contains("Authorization: Bearer tok-123") || head.contains("authorization: Bearer tok-123");
                let m: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                let (ct, out) = match (m["method"].as_str(), m.get("id")) {
                    (_, None) => ("application/json", String::new()),
                    (Some("initialize"), Some(id)) => ("application/json", json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": PROTOCOL, "capabilities": {}}}).to_string()),
                    (Some("tools/list"), Some(id)) => ("application/json", json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [{"name": "ping_home", "description": "x", "inputSchema": {"type": "object"}, "annotations": {"readOnlyHint": true}}]}}).to_string()),
                    (Some("tools/call"), Some(id)) => {
                        let r = json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": if auth_ok { "home ok" } else { "no auth" }}]}});
                        ("text/event-stream", format!("event: message\ndata: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\"}}\n\nevent: message\ndata: {r}\n\n"))
                    }
                    _ => ("application/json", String::new()),
                };
                let resp = format!("HTTP/1.1 200 OK\r\ncontent-type: {ct}\r\nmcp-session-id: sess-9\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{out}", out.len());
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    // SAFETY: test-only.
    unsafe { std::env::set_var("WANG_TEST_HA_TOKEN", "tok-123") };
    let mut cfgs = BTreeMap::new();
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_string(), "Bearer ${WANG_TEST_HA_TOKEN}".to_string());
    cfgs.insert("home".to_string(), ServerCfg { url: Some(format!("http://127.0.0.1:{port}/mcp")), headers, ..Default::default() });
    let m = McpClients::connect_all(&cfgs, None, Duration::from_secs(10)).await;
    assert!(m.failed.is_empty(), "{:?}", m.failed);
    let (text, err, _) = m.call("home__ping_home", &json!({})).await.unwrap();
    assert_eq!((text.as_str(), err), ("home ok", false), "the token from .env was sent and SSE parsed");
    let seen = seen_session.lock().unwrap().clone();
    assert_eq!(seen[0], None, "no session before initialize");
    assert_eq!(seen.last().unwrap().as_deref(), Some("sess-9"), "then the server's session id is echoed");
}
