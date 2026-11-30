//! wang daemon library: agent loop, model clients, tools, and channels.
//! The `wang` binary lives in `wang-cli`.

pub mod agent;
pub mod approvals;
pub mod brain;
pub mod config;
pub mod daemon;
pub mod mcp;
pub mod mcp_client;
pub mod memory;
pub mod model;
pub mod notify;
pub mod orchestrate;
pub mod protocol;
pub mod schedule;
pub mod server;
pub mod sessions;
pub mod skills;
pub mod telegram;
pub mod tools;
pub mod watch;
pub mod workflow;

pub use agent::{Agent, Conversation};
pub use config::Config;

pub(crate) fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    #[test]
    fn lock_recovers_poisoned() {
        let m = std::sync::Arc::new(std::sync::Mutex::new(42i32));
        let m2 = m.clone();
        let _ = std::panic::catch_unwind(move || {
            let _g = m2.lock().unwrap();
            panic!("poison it");
        });
        assert_eq!(*super::lock(&m), 42);
    }
}
