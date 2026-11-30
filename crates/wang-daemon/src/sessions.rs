//! Conversations that survive restarts: each session's history is saved to `wang.db` after
//! every turn and loaded the next time that chat writes, so an update or reboot doesn't make
//! wang forget what you were talking about.
//!
//! Screenshots are replaced by a short note before saving (they're big, and stale anyway).

use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::agent::Conversation;

/// Histories bigger than this are trimmed from the front (whole turns) before saving.
pub const MAX_BYTES: usize = 4 << 20;

pub struct SessionStore {
    conn: Mutex<Connection>,
}

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY, messages TEXT NOT NULL, cli_session TEXT, last_prompt_tokens INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL DEFAULT (datetime('now')))";

/// A user message made only of text starts a turn (tool results are user messages too).
fn starts_turn(m: &Value) -> bool {
    m["role"] == "user" && m["content"].as_array().is_some_and(|c| c.iter().all(|b| b["type"] == "text"))
}

/// Drop whole turns from the front until the JSON fits `max`.
pub fn fit(messages: &[Value], max: usize) -> Vec<Value> {
    let mut msgs = messages.to_vec();
    while serde_json::to_string(&msgs).map(|s| s.len()).unwrap_or(0) > max {
        // The next turn start after the first message.
        match msgs.iter().enumerate().skip(1).find(|(_, m)| starts_turn(m)).map(|(i, _)| i) {
            Some(i) => {
                msgs.drain(..i);
            }
            None => {
                // One giant turn: keep only its first message.
                msgs.truncate(1);
                break;
            }
        }
    }
    msgs
}

impl SessionStore {
    pub fn open(path: &Path) -> Result<Self> {
        let c = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        c.execute_batch(SCHEMA)?;
        Ok(Self { conn: Mutex::new(c) })
    }

    pub fn in_memory() -> Result<Self> {
        let c = Connection::open_in_memory()?;
        c.execute_batch(SCHEMA)?;
        Ok(Self { conn: Mutex::new(c) })
    }

    pub fn load(&self, id: &str) -> Result<Option<Conversation>> {
        let c = crate::lock(&self.conn);
        let row: Option<(String, Option<String>, i64)> = c
            .query_row("SELECT messages, cli_session, last_prompt_tokens FROM sessions WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let Some((msgs, cli, tokens)) = row else { return Ok(None) };
        let mut conv = Conversation::new(id);
        conv.messages = serde_json::from_str(&msgs).unwrap_or_default();
        conv.cli_session = cli;
        conv.last_prompt_tokens = tokens.max(0) as u64;
        Ok(Some(conv))
    }

    pub fn save(&self, conv: &Conversation) -> Result<()> {
        let mut msgs = conv.messages.clone();
        crate::agent::drop_old_images(&mut msgs);
        let msgs = fit(&msgs, MAX_BYTES);
        let json = serde_json::to_string(&msgs)?;
        let c = crate::lock(&self.conn);
        c.execute(
            "INSERT INTO sessions (id, messages, cli_session, last_prompt_tokens, updated_at) VALUES (?1, ?2, ?3, ?4, datetime('now'))
             ON CONFLICT(id) DO UPDATE SET messages = ?2, cli_session = ?3, last_prompt_tokens = ?4, updated_at = datetime('now')",
            params![conv.id, json, conv.cli_session, conv.last_prompt_tokens as i64],
        )?;
        Ok(())
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        crate::lock(&self.conn).execute("DELETE FROM sessions WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Forget chats nobody wrote in for `days`. Returns how many.
    pub fn prune(&self, days: u32) -> Result<usize> {
        let c = crate::lock(&self.conn);
        Ok(c.execute("DELETE FROM sessions WHERE updated_at < datetime('now', ?1)", [format!("-{days} days")])?)
    }

    pub fn count(&self) -> usize {
        crate::lock(&self.conn).query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get::<_, i64>(0)).unwrap_or(0) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user(t: &str) -> Value {
        json!({"role": "user", "content": [{"type": "text", "text": t}]})
    }

    #[test]
    fn round_trip_without_images() {
        let s = SessionStore::in_memory().unwrap();
        let mut c = Conversation::new("tg-42");
        c.messages = vec![
            user("look at my screen"),
            json!({"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "desktop", "input": {"action": "screenshot"}}]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [
                {"type": "text", "text": "Screenshot attached."},
                {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "AAAA"}}]}]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "You have Slack open."}]}),
        ];
        c.cli_session = Some("claude:abc".into());
        c.last_prompt_tokens = 1234;
        s.save(&c).unwrap();
        let back = s.load("tg-42").unwrap().unwrap();
        assert_eq!(back.messages.len(), 4);
        assert_eq!(back.cli_session.as_deref(), Some("claude:abc"));
        assert_eq!(back.last_prompt_tokens, 1234);
        let saved = serde_json::to_string(&back.messages).unwrap();
        assert!(!saved.contains("AAAA") && saved.contains("older screenshot removed"), "{saved}");
        assert_eq!(back.messages[1]["content"][0]["name"], "desktop", "tool calls kept");
        assert!(s.load("nope").unwrap().is_none());
        // Saving again replaces.
        c.messages.push(user("thanks"));
        s.save(&c).unwrap();
        assert_eq!(s.load("tg-42").unwrap().unwrap().messages.len(), 5);
        assert_eq!(s.count(), 1);
        s.delete("tg-42").unwrap();
        assert!(s.load("tg-42").unwrap().is_none());
    }

    #[test]
    fn oversized_histories_lose_whole_turns_from_the_front() {
        let big = "x".repeat(400);
        let mut msgs = vec![];
        for i in 0..10 {
            msgs.push(user(&format!("turn {i} {big}")));
            msgs.push(json!({"role": "assistant", "content": [{"type": "tool_use", "id": format!("t{i}"), "name": "shell", "input": {}}]}));
            msgs.push(json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": format!("t{i}"), "content": big}]}));
            msgs.push(json!({"role": "assistant", "content": [{"type": "text", "text": "ok"}]}));
        }
        let kept = fit(&msgs, 4000);
        assert!(serde_json::to_string(&kept).unwrap().len() <= 4000);
        assert!(starts_turn(&kept[0]), "starts at a turn, never between a tool call and its result");
        assert!(kept[0]["content"][0]["text"].as_str().unwrap().starts_with("turn "));
        assert_eq!(kept.last().unwrap()["content"][0]["text"], "ok", "the newest turn is kept");
        assert_eq!(fit(&msgs, usize::MAX).len(), msgs.len());
    }

    #[test]
    fn prune_keeps_recent_chats() {
        let s = SessionStore::in_memory().unwrap();
        s.save(&Conversation::new("a")).unwrap();
        s.conn.lock().unwrap().execute("UPDATE sessions SET updated_at = datetime('now', '-40 days') WHERE id = 'a'", []).unwrap();
        s.save(&Conversation::new("b")).unwrap();
        assert_eq!(s.prune(30).unwrap(), 1);
        assert!(s.load("a").unwrap().is_none() && s.load("b").unwrap().is_some());
    }
}
