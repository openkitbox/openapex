//! Privacy config parsing and conversion to the engine policy.

use ox_context::privacy::{Decision, FindingKind, PlaceholderStyle};
use ox_core::config::{Config, PrivacyConfig};

fn load(raw: &str) -> anyhow::Result<Config> {
    let dir = std::env::temp_dir()
        .join("ox-privacy-config-tests")
        .join(format!("{}", std::process::id()))
        .join(format!("{}", raw.len()));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("ox.toml");
    std::fs::write(&path, raw)?;
    let config = Config::load_from(path);
    let _ = std::fs::remove_dir_all(&dir);
    config
}

#[test]
fn privacy_config_defaults_to_enabled_natural() {
    let config = Config::default();
    assert!(config.privacy.enabled);
    assert!(config.privacy.personal);
    assert_eq!(config.privacy.style, "natural");

    let policy = config.privacy.to_policy().unwrap();
    assert!(policy.enabled);
    assert_eq!(policy.style, PlaceholderStyle::Natural);
}

#[test]
fn privacy_config_parses_rules_actions_and_allowlist() {
    let config = load(
        r#"
[privacy]
enabled = true
personal = false
style = "token"
words = ["INTERNAL"]
allow = ["example.com"]
actions = { EMAIL = "warn" }

[[privacy.rules]]
kind = "TICKET"
regex = "TKT-[0-9]{6}"
"#,
    )
    .unwrap();

    let privacy: &PrivacyConfig = &config.privacy;
    assert!(!privacy.personal);
    assert_eq!(privacy.style, "token");
    assert_eq!(privacy.words, ["INTERNAL"]);

    let policy = privacy.to_policy().unwrap();
    assert_eq!(policy.style, PlaceholderStyle::Token);
    assert!(!policy.redact_personal);
    assert_eq!(
        policy.actions.get(&FindingKind::Email),
        Some(&Decision::Warn)
    );
    assert_eq!(policy.rules.len(), 1);
}

#[test]
fn privacy_config_rejects_rule_without_pattern_at_load_time() {
    let config = load(
        r#"
[[privacy.rules]]
kind = "BROKEN"
"#,
    );
    assert!(config.is_err());
}

#[test]
fn privacy_config_rejects_unknown_kind_at_load_time() {
    let config = load(
        r#"
[privacy]
kinds = ["EMIAL"]
"#,
    );
    assert!(config.is_err());
}

#[test]
fn attach_privacy_creates_and_reuses_a_key_file() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);

    let dir = std::env::temp_dir()
        .join("ox-privacy-key-tests")
        .join(format!("{}", std::process::id()))
        .join(format!("{}", NEXT.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).unwrap();
    let key_path = dir.join("privacy.key");

    let mut config = Config::default();
    config.attach_privacy_at(&key_path).expect("attach privacy");
    assert!(config.llm.privacy.is_some(), "runtime layer attached");

    let first = std::fs::read(&key_path).expect("key file");
    assert_eq!(first.len(), 32);

    let mut again = Config::default();
    again
        .attach_privacy_at(&key_path)
        .expect("reuse privacy key");
    let second = std::fs::read(&key_path).expect("key file");
    assert_eq!(first, second, "the same key must be reused");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parse_from_bytes_accepts_valid_toml_and_validates() {
    let config = Config::parse_from_bytes(
        std::path::PathBuf::from("ox.toml"),
        br#"
listen = "127.0.0.1:9999"

[privacy]
enabled = true
personal = false
style = "token"
"#,
    )
    .expect("valid TOML bytes must parse");

    assert_eq!(config.listen, "127.0.0.1:9999");
    assert!(!config.privacy.personal);
    assert_eq!(config.privacy.style, "token");
}

#[test]
fn parse_from_bytes_rejects_invalid_utf8_and_invalid_toml() {
    let utf8_err =
        Config::parse_from_bytes(std::path::PathBuf::from("ox.toml"), &[0xff, 0xfe, 0xfd])
            .expect_err("invalid UTF-8 must fail");
    assert!(
        utf8_err.to_string().contains("UTF-8"),
        "unexpected UTF-8 error: {utf8_err}"
    );

    let toml_err =
        Config::parse_from_bytes(std::path::PathBuf::from("ox.toml"), b"listen = [unclosed")
            .expect_err("invalid TOML must fail");
    assert!(
        toml_err.to_string().contains("failed to parse config file"),
        "unexpected TOML error: {toml_err}"
    );
}

#[test]
fn load_strict_from_fails_on_missing_file_while_load_from_defaults() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);

    let dir = std::env::temp_dir()
        .join("ox-strict-config-tests")
        .join(format!("{}", std::process::id()))
        .join(format!("{}", NEXT.fetch_add(1, Ordering::Relaxed)));
    let missing = dir.join("does-not-exist.toml");

    let strict_err = Config::load_strict_from(missing.clone())
        .expect_err("strict load must fail when config file is missing");
    assert!(
        strict_err
            .to_string()
            .contains("failed to read config file"),
        "unexpected strict-load error: {strict_err}"
    );

    let fallback = Config::load_from(missing).expect("startup load_from must default on missing");
    assert_eq!(fallback.privacy.style, "natural");

    std::fs::create_dir_all(&dir).expect("create temp dir");
    let present = dir.join("ox.toml");
    std::fs::write(&present, "listen = \"127.0.0.1:9123\"\n").expect("write config");
    let loaded = Config::load_strict_from(present).expect("strict load must parse existing file");
    assert_eq!(loaded.listen, "127.0.0.1:9123");

    let _ = std::fs::remove_dir_all(&dir);
}
