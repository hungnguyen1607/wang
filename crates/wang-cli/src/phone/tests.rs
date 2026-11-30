use super::*;

#[test]
fn pairing_adds_the_id_and_keeps_comments() {
    let cfg = "[model]\nmodel = \"x\"   # keep me\n\n[telegram]                               # bot token\nallowed_user_ids = []                    # your numeric id\nstream = true\n";
    let out = add_allowed_user(cfg, 42).unwrap().unwrap();
    assert!(out.contains("# keep me") && out.contains("# bot token") && out.contains("# your numeric id"), "{out}");
    let v: toml::Value = toml::from_str(&out).unwrap();
    assert_eq!(v["telegram"]["allowed_user_ids"].as_array().unwrap(), &vec![toml::Value::Integer(42)]);
    assert_eq!(v["telegram"]["stream"].as_bool(), Some(true));
    assert!(add_allowed_user(&out, 42).unwrap().is_none(), "already there");
    let two = add_allowed_user(&out, 7).unwrap().unwrap();
    let v: toml::Value = toml::from_str(&two).unwrap();
    assert_eq!(v["telegram"]["allowed_user_ids"].as_array().unwrap().len(), 2);
    // No [telegram] section at all.
    let v: toml::Value = toml::from_str(&add_allowed_user("[model]\nmodel = \"x\"\n", 5).unwrap().unwrap()).unwrap();
    assert_eq!(v["telegram"]["allowed_user_ids"][0].as_integer(), Some(5));
    assert!(add_allowed_user("[telegram\n", 5).is_err());
}

#[test]
fn the_real_example_config_round_trips() {
    let out = add_allowed_user(config::EXAMPLE_CONFIG, 123456789).unwrap().unwrap();
    let c: Config = toml::from_str(&out).unwrap();
    assert_eq!(c.telegram.allowed_user_ids, vec![123456789]);
    assert_eq!(out.lines().count(), config::EXAMPLE_CONFIG.lines().count(), "only the one line changed");
}

#[test]
fn tokens_are_found_in_pastes() {
    // A made-up token, assembled at runtime so secret scanners don't mistake it for a real one.
    let t = format!("{}:{}", "123456789", ["AAH4", "fake", "FAKE", "fake_", "fake-", "FAKE", "fake", "12345"].concat());
    let t = t.as_str();
    assert_eq!(find_token(t).as_deref(), Some(t));
    let botfather = format!("Done! Congratulations on your new bot.\nUse this token to access the HTTP API:\n{t}\nKeep your token secure");
    assert_eq!(find_token(&botfather).as_deref(), Some(t));
    assert_eq!(find_token(&format!("`{t}`")).as_deref(), Some(t));
    for bad in ["sk-or-v1-abc", "12:short", "abc:AAH4fakeFAKEfake_fake-FAKEfake12345", ""] {
        assert_eq!(find_token(bad), None, "{bad}");
    }
}

#[test]
fn qr_codes_decode_shape() {
    let q = qr("https://t.me/wang_bot?start=ABCDE23456", false).unwrap();
    let rows: Vec<&str> = q.lines().collect();
    let w = rows[0].chars().count();
    assert!(rows.iter().all(|r| r.chars().count() == w), "square-ish block");
    assert!((29..=45).contains(&w), "a small version QR: {w}");
    assert!(rows[0].trim().is_empty(), "quiet zone");
    let ansi = qr("x", true).unwrap();
    assert!(ansi.contains("\x1b[38;5;16;48;5;231m"), "black on white");
}

#[test]
fn logind_rules() {
    // Ubuntu default: nothing set → suspend everywhere.
    assert_eq!(parse_logind(&["[Login]\n#HandleLidSwitch=suspend\n".into()]), Lid { on_ac: "suspend".into(), on_battery: "suspend".into() });
    assert!(!parse_logind(&[]).keeps_running_on_ac());
    // Our drop-in.
    let l = parse_logind(&["[Login]\n".into(), LID_CONF.into()]);
    assert!(l.keeps_running_on_ac() && l.on_battery == "suspend");
    // ExternalPower unset follows HandleLidSwitch; later files win; other sections ignored.
    assert_eq!(parse_logind(&["[Login]\nHandleLidSwitch=ignore\n".into()]).on_ac, "ignore");
    assert_eq!(parse_logind(&["[Login]\nHandleLidSwitchExternalPower=ignore\n".into(), "[Login]\nHandleLidSwitchExternalPower=Suspend\n".into()]).on_ac, "suspend");
    assert_eq!(parse_logind(&["[Other]\nHandleLidSwitch=ignore\n".into()]).on_ac, "suspend");
    assert!(parse_logind(&["[Login]\nHandleLidSwitchExternalPower=lock\n".into()]).keeps_running_on_ac());
}

/// `cargo test -p wang-cli print_qr -- --ignored --nocapture` prints a QR to scan by hand.
#[test]
#[ignore]
fn print_qr() {
    print!("{}", qr("https://t.me/wang_bot?start=ABCDE23456", false).unwrap());
}
