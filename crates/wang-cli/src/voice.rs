//! `wang voice`: push-to-talk and hands-free voice interaction.
#![allow(clippy::chunks_exact_to_as_chunks)]

use crate::prelude::*;
use wang_daemon::protocol::ServerMsg;
use wang_jail::policy::{Bind, Limits, Policy};
use wang_jail::run::{Io, Jail};
use wang_voice::assets::{self, Paths};
use wang_voice::text::Sentences;
use wang_voice::vad::{Endpointer, Event, VadCfg, FRAME, RATE};
use wang_voice::wake;

// ------------------------------------------------------------------ top-level dispatch

pub(crate) async fn voice_cmd(cfg: &Config, _cfg_path: &std::path::Path, action: Option<crate::cli::VoiceAction>, wake_flag: bool, session: String, new: bool) -> Result<()> {
    let dir = assets::default_dir();
    match action {
        Some(crate::cli::VoiceAction::Setup) => setup(&dir).await,
        Some(crate::cli::VoiceAction::Say { text }) => {
            let paths = assets::ready(&dir)?;
            let sentence = text.join(" ");
            if sentence.is_empty() {
                bail!("say: provide some text");
            }
            let mut sp = Speaker::start(&paths).await?;
            sp.say(&sentence);
            sp.finish().await;
            Ok(())
        }
        None => {
            let paths = assets::ready(&dir)?;
            setup::ensure_daemon().await?;
            let sock = wang_daemon::config::socket_path();
            let mut c = Client::connect(&sock).await.map_err(|_| {
                anyhow::anyhow!("wang daemon isn't running. Start it with `wang run`.")
            })?;
            if new {
                c.send(&ClientMsg::New { session: session.clone() }).await?;
                c.recv().await?;
            }
            if wake_flag {
                voice_wake(cfg, &paths, &mut c, &session).await
            } else {
                voice_push_to_talk(&paths, &mut c, &session).await
            }
        }
    }
}

// ------------------------------------------------------------------ setup

async fn setup(dir: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let log = |m: &str| eprintln!("  {m}");
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;

    let mb = assets::total_bytes() / 1_000_000;
    eprintln!("wang voice setup will download ~{mb} MB: whisper.cpp (STT) + Piper (TTS) + models.");
    eprint!("Continue? [y/N] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if !matches!(answer.trim(), "y" | "Y" | "yes") {
        eprintln!("aborted.");
        return Ok(());
    }

    for asset in assets::ALL {
        let dest = dir.join(asset.file);
        wang_vm::setup::download(asset.url, &dest, asset.sha256, &log).await?;
    }

    // Unpack whisper and piper archives.
    for tgz_name in ["whisper.tgz", "piper.tgz"] {
        let tgz = dir.join(tgz_name);
        if tgz.exists() {
            eprintln!("  unpacking {tgz_name}...");
            let st = std::process::Command::new("tar").arg("xzf").arg(&tgz).arg("-C").arg(dir).status()?;
            if !st.success() {
                bail!("extracting {tgz_name} failed");
            }
            std::fs::remove_file(&tgz).ok();
        }
    }

    let paths = assets::ready(dir)?;
    eprintln!("  all assets ready. Running smoke test...");

    let rundir = run_dir();
    std::fs::create_dir_all(&rundir)?;
    std::fs::set_permissions(&rundir, std::fs::Permissions::from_mode(0o700))?;
    let raw_path = rundir.join("smoke.raw");
    let status = std::process::Command::new(&paths.piper_bin)
        .env("LD_LIBRARY_PATH", &paths.piper_dir)
        .args(["--model"])
        .arg(&paths.voice_onnx)
        .args(["--output-raw"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut ch| {
            use std::io::Write;
            if let Some(mut s) = ch.stdin.take() { let _ = s.write_all(b"wang voice is ready\n"); }
            let out = ch.wait_with_output()?;
            std::fs::write(&raw_path, &out.stdout)?;
            Ok(out.status)
        });
    if let Ok(s) = status && s.success() && raw_path.exists() {
        let rate = piper_rate(&paths);
        let raw = std::fs::read(&raw_path)?;
        let samples: Vec<i16> = raw.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        let factor = rate as f64 / 16000.0;
        let resampled: Vec<i16> = (0..(samples.len() as f64 / factor) as usize)
            .map(|i| samples[(i as f64 * factor) as usize])
            .collect();
        let wav_path = rundir.join("smoke.wav");
        std::fs::write(&wav_path, wav_bytes(&resampled))?;
        let jail = Jail::new()?;
        if let Ok(transcript) = transcribe(&jail, &paths, &paths.base, &wav_path).await {
            eprintln!("  transcription smoke test: \"{transcript}\"");
        }
    }

    std::fs::remove_dir_all(&rundir).ok();
    eprintln!("wang voice is ready. Try: wang voice say hello · wang voice · wang voice --wake");
    Ok(())
}

// ------------------------------------------------------------------ push-to-talk loop

async fn voice_push_to_talk(paths: &Paths, c: &mut Client, session: &str) -> Result<()> {
    let jail = Jail::new()?;
    eprintln!("wang voice — press Enter and speak (Ctrl+C to quit)");

    let mut p = crate::chat::Printer { at_line_start: true, color: std::io::stderr().is_terminal() };
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();

    loop {
        eprint!("> (press Enter) ");
        std::io::stderr().flush()?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => { eprintln!(); break; }
            line = lines.next_line() => {
                if line?.is_none() { break; }
            }
        }

        eprintln!("listening…");
        let samples = match listen(VadCfg::default()).await? {
            Some(s) => s,
            None => { eprintln!("(didn't hear anything)"); continue; }
        };

        let rundir = run_dir();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir_all(&rundir)?;
            std::fs::set_permissions(&rundir, std::fs::Permissions::from_mode(0o700))?;
        }
        let wav_path = rundir.join("u.wav");
        std::fs::write(&wav_path, wav_bytes(&samples))?;

        let text = transcribe(&jail, paths, &paths.base, &wav_path).await?;
        let _ = std::fs::remove_dir_all(&rundir);
        if text.is_empty() { eprintln!("(didn't catch that)"); continue; }
        eprintln!("you: {text}");

        let mut sentences = Sentences::new();
        let mut sp = Speaker::start(paths).await?;
        let mut hook = |msg: &ServerMsg| {
            if let ServerMsg::Text { delta } = msg {
                for s in sentences.push(delta) { sp.say(&s); }
            } else if matches!(msg, ServerMsg::ApprovalRequest { .. }) {
                sp.say("I need your OK for that. Answer on the screen or your phone.");
            }
        };
        run_message_voice(c, &mut p, session, &text, &mut hook).await?;
        if let Some(s) = sentences.finish() { sp.say(&s); }
        sp.finish().await;
    }
    Ok(())
}

// ------------------------------------------------------------------ wake loop

async fn voice_wake(cfg: &Config, paths: &Paths, c: &mut Client, session: &str) -> Result<()> {
    let jail = Jail::new()?;
    let name = cfg.persona.name.clone();
    eprintln!("hands-free: audio is transcribed on this laptop only; nothing is sent until it hears \"{name}\"");
    eprintln!("say \"{name}, …\"");

    let mut p = crate::chat::Printer { at_line_start: true, color: std::io::stderr().is_terminal() };

    loop {
        let samples = match listen(VadCfg { start_timeout_ms: 60_000, ..VadCfg::default() }).await? {
            Some(s) => s,
            None => continue,
        };

        let rundir = run_dir();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir_all(&rundir)?;
            std::fs::set_permissions(&rundir, std::fs::Permissions::from_mode(0o700))?;
        }
        let wav_path = rundir.join("u.wav");
        std::fs::write(&wav_path, wav_bytes(&samples))?;

        let rough = transcribe(&jail, paths, &paths.tiny, &wav_path).await?;
        let cmd = match wake::heard(&rough, &name) {
            None => { let _ = std::fs::remove_dir_all(&rundir); continue; }
            Some(c) => c,
        };

        let text = if cmd.is_empty() {
            let mut sp = Speaker::start(paths).await?;
            sp.say("Yes?");
            sp.finish().await;
            let follow = match listen(VadCfg::default()).await? {
                Some(s) => s,
                None => { let _ = std::fs::remove_dir_all(&rundir); continue; }
            };
            std::fs::write(&wav_path, wav_bytes(&follow))?;
            transcribe(&jail, paths, &paths.base, &wav_path).await?
        } else {
            let full = transcribe(&jail, paths, &paths.base, &wav_path).await?;
            wake::heard(&full, &name).filter(|c| !c.is_empty()).unwrap_or(cmd)
        };
        let _ = std::fs::remove_dir_all(&rundir);

        if text.is_empty() { continue; }
        eprintln!("you: {text}");

        let mut sentences = Sentences::new();
        let mut sp = Speaker::start(paths).await?;
        let mut hook = |msg: &ServerMsg| {
            if let ServerMsg::Text { delta } = msg {
                for s in sentences.push(delta) { sp.say(&s); }
            } else if matches!(msg, ServerMsg::ApprovalRequest { .. }) {
                sp.say("I need your OK for that. Answer on the screen or your phone.");
            }
        };
        run_message_voice(c, &mut p, session, &text, &mut hook).await?;
        if let Some(s) = sentences.finish() { sp.say(&s); }
        sp.finish().await;
    }
}

// ------------------------------------------------------------------ shared send helper

async fn run_message_voice(c: &mut Client, p: &mut crate::chat::Printer, session: &str, text: &str, hook: &mut dyn FnMut(&ServerMsg)) -> Result<()> {
    c.send(&ClientMsg::Message { session: session.into(), text: text.into(), voice: true }).await?;
    loop {
        let msg = c.recv().await?;
        hook(&msg);
        match &msg {
            ServerMsg::Text { delta } => p.text(delta),
            ServerMsg::ToolStart { name, detail } => p.side(&format!("  → {name}: {detail}")),
            ServerMsg::ToolEnd { name, ok, ms, .. } => p.side(&format!("  {} {name} {:.2}s", if *ok { "✓" } else { "✗" }, *ms as f64 / 1e3)),
            ServerMsg::ApprovalRequest { id, tool, detail } => {
                p.newline();
                eprintln!("  ? approve on your phone or run `wang approve {id}` / `wang deny {id}`\n      {tool}: {detail}");
            }
            ServerMsg::ApprovalResult { decision, .. } => p.side(&format!("  {decision}")),
            ServerMsg::Done { footer, .. } => { p.newline(); eprintln!("{footer}"); return Ok(()); }
            ServerMsg::Error { message } => { p.newline(); eprintln!("error: {message}"); return Ok(()); }
            ServerMsg::Ok | ServerMsg::Tools { .. } | ServerMsg::ToolResult { .. } => {}
        }
    }
}

// ------------------------------------------------------------------ recording

async fn listen(cfg: VadCfg) -> Result<Option<Vec<i16>>> {
    use tokio::io::AsyncReadExt;
    let (mut child, mut rx) = recorder()?;
    let mut ep = Endpointer::new(cfg);
    let mut all: Vec<i16> = Vec::new();
    let mut buf = vec![0u8; FRAME * 2];

    // Check that audio is flowing within 2 s.
    let first = tokio::time::timeout(std::time::Duration::from_secs(2), rx.read(&mut buf[..2])).await;
    match first {
        Err(_) | Ok(Ok(0)) => {
            let _ = child.kill().await;
            bail!("no microphone input (is a mic selected? try `pw-record test.wav`)");
        }
        Ok(Err(e)) => return Err(e.into()),
        Ok(Ok(n)) => {
            let samples: Vec<i16> = buf[..n & !1].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
            if !samples.is_empty() {
                all.extend_from_slice(&samples);
                let ev = ep.push(&samples);
                if matches!(ev, Event::Done | Event::NoSpeech) {
                    let _ = child.kill().await;
                    return Ok(if matches!(ev, Event::Done) { Some(all) } else { None });
                }
            }
        }
    }

    loop {
        let n = match rx.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        let samples: Vec<i16> = buf[..n & !1].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        all.extend_from_slice(&samples);
        match ep.push(&samples) {
            Event::Done => break,
            Event::NoSpeech => { let _ = child.kill().await; return Ok(None); }
            _ => {}
        }
    }
    let _ = child.kill().await;
    Ok(if ep.speaking() { Some(all) } else { None })
}

fn recorder() -> Result<(tokio::process::Child, tokio::process::ChildStdout)> {
    let has_pw = crate::setup::which("pw-record").is_some();
    let mut cmd = if has_pw {
        let mut c = tokio::process::Command::new("pw-record");
        c.args(["--rate", "16000", "--channels", "1", "--format", "s16", "-"]);
        c
    } else {
        let mut c = tokio::process::Command::new("arecord");
        c.args(["-q", "-f", "S16_LE", "-r", "16000", "-c", "1", "-t", "raw", "-"]);
        c
    };
    cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| anyhow::anyhow!("couldn't start recorder ({e}); is pw-record or arecord installed?"))?;
    let stdout = child.stdout.take().context("recorder stdout")?;
    Ok((child, stdout))
}

// ------------------------------------------------------------------ transcription

async fn transcribe(jail: &Jail, p: &Paths, model: &std::path::Path, wav: &std::path::Path) -> Result<String> {
    let wav_dir = wav.parent().context("wav has no parent")?;
    let policy = Policy {
        read: vec![],
        write: vec![],
        binds: vec![
            Bind { src: p.whisper_dir.clone(), dst: std::path::PathBuf::from("/stt/bin"), writable: false },
            Bind { src: model.to_path_buf(), dst: std::path::PathBuf::from("/stt/model.bin"), writable: false },
            Bind { src: wav_dir.to_path_buf(), dst: std::path::PathBuf::from("/stt/in"), writable: false },
        ],
        domains: vec![],
        env: vec![("LD_LIBRARY_PATH".into(), "/stt/bin".into())],
        limits: Limits {
            memory_bytes: 1 << 30,
            cpus: 4.0,
            pids: 64,
            timeout: std::time::Duration::from_secs(60),
            tmp_bytes: 0,
            max_output_bytes: 256 * 1024,
        },
        ..Default::default()
    };
    let bin_name = p.whisper_bin.file_name().context("whisper bin name")?.to_string_lossy().into_owned();
    let argv: Vec<String> = vec![
        format!("/stt/bin/{bin_name}"),
        "-m".into(), "/stt/model.bin".into(),
        "-f".into(), "/stt/in/u.wav".into(),
        "-l".into(), "en".into(),
        "-nt".into(), "-np".into(),
        "-t".into(), "4".into(),
    ];
    let r = jail.run(&policy, &argv, Io::Capture).await?;
    if r.exit_code != 0 {
        let last = String::from_utf8_lossy(&r.stderr).lines().last().unwrap_or("").to_string();
        bail!("whisper exited {}: {last}", r.exit_code);
    }
    let raw = String::from_utf8_lossy(&r.stdout).to_string();
    let clean = strip_annotations(&raw);
    Ok(clean.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn strip_annotations(s: &str) -> String {
    let mut out = String::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'[' || b[i] == b'(' {
            let close = if b[i] == b'[' { b']' } else { b')' };
            if let Some(j) = b[i..].iter().position(|&c| c == close) {
                i += j + 1;
                continue;
            }
        }
        out.push(b[i] as char);
        i += 1;
    }
    out
}

// ------------------------------------------------------------------ TTS

pub(crate) struct Speaker {
    tx: tokio::sync::mpsc::UnboundedSender<String>,
    writer: tokio::task::JoinHandle<()>,
    player: tokio::process::Child,
    copy: tokio::task::JoinHandle<()>,
}

impl Speaker {
    pub(crate) async fn start(p: &Paths) -> Result<Self> {
        let jail = Jail::new()?;
        let json_path = p.voice_onnx.with_extension("onnx.json");
        let mut binds = vec![
            Bind { src: p.piper_dir.clone(), dst: std::path::PathBuf::from("/tts/piper"), writable: false },
            Bind { src: p.voice_onnx.clone(), dst: std::path::PathBuf::from("/tts/voice.onnx"), writable: false },
        ];
        if json_path.exists() {
            binds.push(Bind { src: json_path, dst: std::path::PathBuf::from("/tts/voice.onnx.json"), writable: false });
        }
        let policy = Policy {
            read: vec![],
            write: vec![],
            binds,
            domains: vec![],
            env: vec![("LD_LIBRARY_PATH".into(), "/tts/piper".into())],
            limits: Limits {
                memory_bytes: 512 << 20,
                cpus: 2.0,
                pids: 32,
                timeout: std::time::Duration::from_secs(600),
                tmp_bytes: 0,
                max_output_bytes: 50 * 1024 * 1024,
            },
            ..Default::default()
        };
        let argv: Vec<String> = vec![
            "/tts/piper/piper".into(),
            "--model".into(), "/tts/voice.onnx".into(),
            "--output-raw".into(),
        ];

        let rate = piper_rate(p);
        let mut piper = jail.spawn_piped(&policy, &argv).await?;

        let piper_stdout = piper.stdout.take();
        let mut piper_stdin = piper.stdin.take();
        let mut player = player(rate)?;
        let player_stdin = player.stdin.take();

        // Channel: say() → writer task → piper stdin (avoids block_on in async context).
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let writer = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            while let Some(line) = rx.recv().await {
                if let Some(ref mut s) = piper_stdin {
                    let _ = s.write_all(line.as_bytes()).await;
                }
            }
            // Channel closed: drop stdin to signal EOF to piper.
            drop(piper_stdin);
        });

        let copy = tokio::spawn(async move {
            if let (Some(mut src), Some(mut dst)) = (piper_stdout, player_stdin) {
                use tokio::io::AsyncWriteExt;
                let _ = tokio::io::copy(&mut src, &mut dst).await;
                let _ = dst.shutdown().await;
            }
        });

        Ok(Self { tx, writer, player, copy })
    }

    pub(crate) fn say(&mut self, text: &str) {
        let line = format!("{}\n", text.replace('\n', " "));
        let _ = self.tx.send(line);
    }

    pub(crate) async fn finish(self) {
        drop(self.tx);  // signals writer to close piper stdin
        let _ = self.writer.await;
        let _ = self.copy.await;
        let _ = self.player.wait_with_output().await;
    }
}

fn player(rate: u32) -> Result<tokio::process::Child> {
    let has_pw = crate::setup::which("pw-play").is_some();
    let mut cmd = if has_pw {
        let mut c = tokio::process::Command::new("pw-play");
        c.args(["--rate", &rate.to_string(), "--channels", "1", "--format", "s16", "-"]);
        c
    } else {
        let mut c = tokio::process::Command::new("aplay");
        c.args(["-q", "-f", "S16_LE", "-r", &rate.to_string(), "-c", "1", "-t", "raw", "-"]);
        c
    };
    cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).kill_on_drop(true);
    cmd.spawn().context("couldn't start audio player (pw-play or aplay)")
}

fn piper_rate(p: &Paths) -> u32 {
    let json_path = p.voice_onnx.with_extension("onnx.json");
    if let Ok(data) = std::fs::read_to_string(&json_path)
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&data)
        && let Some(r) = v["audio"]["sample_rate"].as_u64()
    {
        return r as u32;
    }
    22050
}

// ------------------------------------------------------------------ utilities

fn run_dir() -> std::path::PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("wang/voice-{}", std::process::id()))
}

pub(crate) fn wav_bytes(samples: &[i16]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut h = Vec::with_capacity(44 + data_len as usize);
    let rate = RATE as u32;
    let byte_rate = rate * 2;
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&(36 + data_len).to_le_bytes());
    h.extend_from_slice(b"WAVE");
    h.extend_from_slice(b"fmt ");
    h.extend_from_slice(&16u32.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes());  // PCM
    h.extend_from_slice(&1u16.to_le_bytes());  // mono
    h.extend_from_slice(&rate.to_le_bytes());
    h.extend_from_slice(&byte_rate.to_le_bytes());
    h.extend_from_slice(&2u16.to_le_bytes());  // block align
    h.extend_from_slice(&16u16.to_le_bytes()); // bits/sample
    h.extend_from_slice(b"data");
    h.extend_from_slice(&data_len.to_le_bytes());
    for &s in samples {
        h.extend_from_slice(&s.to_le_bytes());
    }
    h
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_is_correct() {
        let samples = vec![0i16; 16000];
        let wav = wav_bytes(&samples);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(wav.len(), 44 + 16000 * 2);
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16000u32);
    }

    #[test]
    fn transcript_cleanup() {
        assert_eq!(strip_annotations("[BLANK_AUDIO]").trim(), "");
        assert_eq!(strip_annotations("Hello (music) world").trim(), "Hello  world");
        assert_eq!(strip_annotations("hi there").trim(), "hi there");
    }

    #[test]
    fn piper_rate_fallback() {
        let p = Paths {
            whisper_dir: "/tmp".into(),
            whisper_bin: "/tmp/w".into(),
            tiny: "/tmp/t".into(),
            base: "/tmp/b".into(),
            piper_dir: "/tmp".into(),
            piper_bin: "/tmp/p".into(),
            voice_onnx: "/tmp/voice.onnx".into(),
        };
        assert_eq!(piper_rate(&p), 22050);
    }
}
