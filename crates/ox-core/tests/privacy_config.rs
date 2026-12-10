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
