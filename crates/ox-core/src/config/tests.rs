use std::path::PathBuf;

use super::{Config, MAX_ARCHIVE_RETENTION_DAYS, MctxConfig};

#[test]
fn automations_are_enabled_by_default_but_can_be_disabled() {
    assert!(Config::default().automations);

    let parsed = Config::parse_from_bytes(PathBuf::from("ox.toml"), b"automations = false\n")
        .expect("explicit automation disable should parse");
    assert!(!parsed.automations);
}

#[test]
fn archive_retention_days_defaults_to_thirty() {
    let default = MctxConfig::default();
    assert_eq!(default.archive_retention_days, 30);

    let parsed = Config::parse_from_bytes(PathBuf::from("ox.toml"), b"[magic_context]\n")
        .expect("empty magic_context section should parse");
    assert_eq!(parsed.magic_context.archive_retention_days, 30);
}

#[test]
fn archive_retention_days_zero_disables_purge() {
    let cfg = MctxConfig {
        archive_retention_days: 0,
        ..MctxConfig::default()
    }
    .validated();
    assert_eq!(cfg.archive_retention_days, 0);

    let parsed = Config::parse_from_bytes(
        PathBuf::from("ox.toml"),
        b"[magic_context]\narchive_retention_days = 0\n",
    )
    .expect("zero archive_retention_days should parse");
    assert_eq!(parsed.magic_context.archive_retention_days, 0);
}

#[test]
fn archive_retention_days_clamps_above_maximum() {
    let at_max = MctxConfig {
        archive_retention_days: MAX_ARCHIVE_RETENTION_DAYS,
        ..MctxConfig::default()
    }
    .validated();
    assert_eq!(at_max.archive_retention_days, 3_650);

    let above = MctxConfig {
        archive_retention_days: 5_000,
        ..MctxConfig::default()
    }
    .validated();
    assert_eq!(above.archive_retention_days, 3_650);

    let parsed = Config::parse_from_bytes(
        PathBuf::from("ox.toml"),
        b"[magic_context]\narchive_retention_days = 999999\n",
    )
    .expect("large archive_retention_days should clamp");
    assert_eq!(parsed.magic_context.archive_retention_days, 3_650);
}
