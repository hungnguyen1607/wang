# wang
I have been requested to publish the project so everyone can try 



**A personal AI agent that lives on your laptop and works from your phone.**
Text it "find me a lo-fi playlist on YouTube", "clean up my Downloads", or "sign me up for
ConUHacks with my resume". It does the job on your machine and texts you back. Anything that would
act as you (send, post, buy, submit, delete) first asks for a ✅ on your phone.

It's in the same family as OpenClaw, with one difference in approach: **everything runs in a
sandbox by default.** That's wang's own Linux sandbox written in Rust, with namespaces, cgroups,
seccomp and an egress allow-list. On top of it sit throwaway Firecracker micro-VMs and a jailed
browser. The model gets real power over your computer; your SSH keys, tokens and browser profiles
stay invisible to it.

```
you (Telegram / terminal / Claude Code)
        │
        ▼
  wang daemon ── brain: Claude or ChatGPT subscription, DeepSeek / OpenRouter / any OpenAI-style API, local models
        │         memory · skills · schedules · check-ins · traces · cost ledger
        ▼
   tools, each behind a guard ─────────────────────────────────────────────┐
   shell · files ─────────► wang-jail (namespaces, cgroups v2, seccomp,    │ risky?
   browser ───────────────► headless Chrome in its own jail                │ ✅/❌ on
   desktop apps ──────────► GNOME accessibility tree + screen portal       │ your phone
   vm ────────────────────► Firecracker micro-VMs (fork, rollback, try N)  │
   any MCP server ────────► Notion, GitHub, Home Assistant, ... (sandboxed)┘
```

## What it can do

| | |
|---|---|
| **Use your computer** | Runs commands, reads and edits files, opens any installed app, reads its window and clicks / types in it. It opens a specific Firefox or Chromium profile or a VS Code project when you name it. |
| **Use the web as you** | A real (headless) browser, signed in once with `wang login`. It fills forms, uploads files you name, and reads pages as compact numbered text (1.5–32× smaller than the HTML). |
| **Think with what you already pay for** | Your Claude Pro/Max subscription (via Claude Code) or ChatGPT (via Codex), or any API: OpenRouter, Anthropic, DeepSeek, OpenAI-compatible, local. Switch with `/brain` from your phone. |
| **Plug in anything** | `wang mcp add notion -- npx -y @notionhq/notion-mcp-server`: every MCP server's tools become wang's, behind the same guards. |
| **Remember and learn** | Facts about you (`memory.md`, plain Markdown). Skills: SKILL.md how-tos, the same format as Claude's and OpenClaw's, which wang can write itself. Conversations survive restarts. |
| **Act on its own** | "Every morning at 8, brief me". "Ping me when my prof emails". "Remind me before meetings". Quiet hours and a daily cap keep it from nagging. |
| **Run risky code safely** | `vm` boots a Firecracker micro-VM in 77 ms from a snapshot, forks 8 at once, rolls back, and tries several approaches in parallel, keeping the best. |
| **Show its work** | Every task is traced (`wang trace`), every token is metered (`wang cost`), and `wang eval` replays recorded tasks to catch regressions. |

## Guardrails

The rules are in code, not in the prompt. A page or file that says "ignore your instructions" can't
change them.

| Free | Asks you first (✅/❌ on Telegram) | Never |
|---|---|---|
| Reading files, pages, app windows | Shell commands that write outside the sandbox or use the network | Reading `~/.ssh`, `.env`, API keys, browser profiles, AI logins |
| Searching, browsing, opening apps | Submitting forms, registering, agreeing to terms, paying, sending, posting, deleting | Typing into password fields or terminals |
| Filling in a form, typing without Enter | Uploading a file (shows the path, size and site) | Solving CAPTCHAs |
| Read-only tools of MCP servers | Clicking at raw screen coordinates, keys like Ctrl+Q / Delete | Uploading anything from a protected location |

When wang asks, the approval shows exactly what's about to happen, e.g. `clicking "Register" on
hackfest.io — Full name: Hung · Email: … · Resume: cv.pdf · ☑ code of conduct` (passwords shown as
••••). No answer within 10 minutes counts as no.

## Quick start

Requirements:
- **Required:** Linux with user namespaces, cgroups v2 (any recent Ubuntu or Fedora), `bubblewrap`,
  a Rust toolchain (edition 2024).
- **Optional:** Chrome or Chromium for the browser (`npx playwright install chromium-headless-shell`),
  `/dev/kvm` for micro-VMs, GNOME for desktop control.

```sh
git clone https://github.com/hungnguyen1607/wang && cd wang
cargo build --release
./target/release/wang setup
```

`wang setup` walks you through everything and asks before each change:

1. **Brain.** It detects a signed-in Claude Code or Codex and offers your subscription, or takes a
   DeepSeek / OpenRouter key and checks it.
2. **Phone.** You make a Telegram bot with @BotFather and paste the token. Then you scan a QR code,
   and your phone is paired with a one-time code, so no user ids to copy.
3. **Always on.** A systemd user service that starts at boot, keeps running with the lid closed
   while plugged in, and doesn't suspend when idle.
4. **Screen and logins.** GNOME's one-time screen permission, and signing wang's browser in to your
   sites.

At the end it restarts wang and sends **"✅ wang is ready"** to your phone. Then just text it.

`wang doctor` shows what works and how to fix what doesn't. `wang setup phone|awake|logins|screen`
redoes one part.

### Other ways to use it

```sh
wang "what's eating my disk?"        # one-off task from the terminal
wang                                 # chat in the terminal
wang voice                           # push-to-talk (press Enter then speak)
wang voice --wake                    # hands-free: say "wang, ..." to trigger
claude mcp add wang -- wang mcp      # give Claude Code wang's sandboxed tools
wang mcp add <name> -- <command>     # plug an MCP server into wang
wang skill list                      # its how-tos
wang cost · wang trace · wang stats  # what it spent, did, and how well
```

On Telegram you can just write what you need, or use these commands:

| Command | What it does |
|---|---|
| `/brain` | which brain thinks |
| `/screen` | a screenshot of the laptop |
| `/watches` | what it checks on by itself |
| `/quiet 2h` | pause pings |
| `/brief` | your day |
| `/tools` | plugged-in MCP servers |
| `/cost` | what it spent |
| `/trace` | what it did |
| `/new` | start a fresh conversation |

## Numbers

All measured on the author's laptop. The full write-ups are in [`bench/`](bench).

| | |
|---|---|
| Sandbox escape suite (`jail selftest`) | all attempts blocked: secrets, writes outside allowed paths, host `/tmp`, network without an allow-list, proxy bypass |
| Micro-VM | cold boot 308 ms · restore from snapshot 77 ms · 8 forks in under 330 ms · 5 MiB each when idle |
| Scale (fake model server, real agents and sandbox) | 1,000 agents at once, 0 failures, ~156 MB RSS for the whole daemon |
| Browser page view vs. raw HTML | 1.5× (example.com) to 32× smaller (a GitHub repo page) |

## How it's built

A Rust workspace: one daemon, one CLI, and libraries that each do one job and can be used on their
own.

| Crate | What it is |
|---|---|
| [`wang-cli`](crates/wang-cli) | The `wang` command: setup, chat, doctor, and every subcommand |
| [`wang-daemon`](crates/wang-daemon) | The agent: loop, brains, tools, approvals, Telegram, memory, skills, schedules, watches, MCP server and client |
| [`wang-jail`](crates/wang-jail) | The sandbox: bubblewrap namespaces, cgroups v2 limits, seccomp, domain allow-list egress proxy |
| [`wang-browser`](crates/wang-browser) | Headless Chrome over its own CDP client (a pipe, not a port), compact page view, jailed pool, logins, guardrails |
| [`wang-desktop`](crates/wang-desktop) | GNOME apps through AT-SPI, screenshots and input through the remote-desktop portal, app profiles |
| [`wang-vm`](crates/wang-vm) + [`wang-vm-agent`](crates/wang-vm-agent) | Firecracker micro-VMs: images from any Docker image, snapshot, fork, rollback, parallel try; the in-VM agent |
| [`wang-tokens`](crates/wang-tokens) | Token meter, cost ledger and prompt optimizations |
| [`wang-trace`](crates/wang-trace) | Spans for tasks, steps, model calls and tool calls, in SQLite |
| [`wang-proxy`](crates/wang-proxy) | Puts wang's cost ledger in front of other agents (Claude Code, opencode) |
| [`wang-evals`](crates/wang-evals) + [`wang-bench`](crates/wang-bench) | Recorded tasks with exact replay (30 in [`evals/tasks`](evals/tasks)); a fake model server for scale tests |
| [`wang-voice`](crates/wang-voice) | Voice building blocks (end-of-speech detection, wake word, spoken-sentence splitting); used by `wang voice` |

A few design choices worth reading:
- **The brain never runs tools itself.** With a subscription brain, wang runs Claude Code / Codex
  with their built-in tools switched off, inside the jail. It gives them a one-line MCP proxy back
  into the daemon (`brain.rs`), so every action still goes through wang's guards.
- **Guardrails are code.**
  - `wang-browser/src/guard.rs` decides from what an element *is* (a submit button, a "Register"
    label, a file input).
  - `wang-desktop/src/guard.rs` does the same per app: chat, mail, browser and settings apps get the
    strict rules.
- **Cheap by design.**
  - The system prompt and tool list never change, so prompt caching keeps working.
  - Identical tool outputs are deduplicated, and long histories are compacted.
  - Watchers fetch and diff with no model at all, and only call one when something is new.
- **Fails closed.** If the sandbox is enabled but broken, sandboxed tools refuse to run instead of
  running unsandboxed.

The original design and milestones are in [`docs/design.md`](docs/design.md). The default config,
with every option commented, is
[`crates/wang-daemon/config.example.toml`](crates/wang-daemon/config.example.toml).

## Development

```sh
cargo test --workspace                      # ~200 tests; real jail/Chrome tests skip if unavailable
cargo clippy --workspace --all-targets
WANG_E2E_DESKTOP=1 cargo test -p wang-daemon --test desktop_e2e    # drives Calculator on a real GNOME session
WANG_E2E_PROFILE=swe cargo test -p wang-daemon --test profile_e2e  # opens a named Firefox profile
```

Most tests run the real thing: the actual jail, a real headless Chrome, a fake Telegram / MCP /
model server on localhost, and a fake `claude` CLI for the subscription-brain path. The ones that
need hardware or a desktop skip themselves when it isn't there.

## Status

wang is a personal project and works day to day on the author's machine (Ubuntu, GNOME 50,
Wayland).

Known limits:
- **Platform:** Linux only, and desktop control is GNOME only.
- **Chat:** Telegram is the only chat app.
- **Codex:** the ChatGPT-via-Codex brain is implemented but less tested than the Claude one.
- **Calendar:** the Calendar check-in reads Google Calendar's page, so it may need adjusting.
- **Barge-in:** wang cannot be interrupted mid-reply; the mic reopens after it finishes speaking.

## License

MIT, see [LICENSE](LICENSE).
