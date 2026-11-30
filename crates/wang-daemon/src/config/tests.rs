use super::*;

#[test]
fn example_parses() {
    let c: Config = toml::from_str(EXAMPLE_CONFIG).unwrap();
    assert_eq!(c.model.provider, "openrouter");
    assert_eq!(c.model.model_id(), "anthropic/claude-haiku-5.5");
    assert_eq!(c.agent.max_steps, 20);
    assert_eq!(c.agent.loop_fail_limit, 3);
    assert!(c.ntfy.topic.is_empty());
    assert!(c.sandbox.enabled);
    let p = c.sandbox.policy().unwrap();
    assert_eq!(p.limits.memory_bytes, 512 << 20);
    assert_eq!(p.read, vec![wang_jail::policy::home()]);
    assert_eq!(c.web_fetch.domains, vec!["*"]);
    assert!(c.telegram.allowed_user_ids.is_empty() && c.telegram.stream && c.telegram.alerts);
    let t: Config = toml::from_str("[telegram]\nallowed_user_ids = [42]\nstream = false").unwrap();
    assert_eq!(t.telegram.allowed_user_ids, vec![42]);
    assert!(!t.telegram.stream);
}

#[test]
fn defaults_per_provider() {
    let c: Config = toml::from_str("").unwrap();
    assert_eq!(c.model.model_id(), "anthropic/claude-haiku-5.5");
    let c: Config = toml::from_str("[model]\nprovider = \"anthropic\"").unwrap();
    assert_eq!(c.model.model_id(), "claude-opus-5-5");
}
