use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use opencode_local::cli_config::CliConfig;
use opencode_local::cli_config::Info;
use opencode_local::cli_config::Resolved;
use opencode_local::paths::Paths;

use crate::config;

struct TempDir {
    root: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "ox-client-test-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create isolated test temp directory");
        Self { root }
    }

    fn paths(&self) -> Paths {
        let home = self.root.join("home");
        let config = self.root.join("config");
        let state = self.root.join("state");
        let cache = self.root.join("cache");
        let data = self.root.join("data");
        let tmp = self.root.join("tmp");
        Paths::from_vars(|name| match name {
            "HOME" | "USERPROFILE" => Some(home.as_os_str().to_os_string()),
            "XDG_CONFIG_HOME" => Some(config.as_os_str().to_os_string()),
            "XDG_STATE_HOME" => Some(state.as_os_str().to_os_string()),
            "XDG_CACHE_HOME" => Some(cache.as_os_str().to_os_string()),
            "XDG_DATA_HOME" => Some(data.as_os_str().to_os_string()),
            "TMPDIR" | "TMP" | "TEMP" => Some(tmp.as_os_str().to_os_string()),
            _ => None,
        })
        .expect("build isolated Paths")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent directory for cli.json");
    }
    fs::write(path, content).expect("write test cli.json");
}

#[test]
fn config_defaults_enable_terminal_results() {
    let mut info = Info::default();
    config::apply_defaults(&mut info);
    assert!(
        info.experiment("terminal-results"),
        "default Info should enable terminal-results"
    );

    let resolved = Resolved::new(info, |_| None);
    assert!(
        resolved.info.experiment("terminal-results"),
        "Resolved config should preserve default terminal-results=true"
    );
}

#[test]
fn config_defaults_preserve_explicit_false() {
    let mut info = Info::default();
    info.experimental
        .get_or_insert_default()
        .insert("terminal-results".to_owned(), false);

    config::apply_defaults(&mut info);
    assert!(
        !info.experiment("terminal-results"),
        "explicit terminal-results=false must not be overridden"
    );

    let resolved = Resolved::new(info, |_| None);
    assert!(
        !resolved.info.experiment("terminal-results"),
        "Resolved config should preserve explicit terminal-results=false"
    );
}

#[test]
fn config_defaults_preserve_explicit_true_and_other_flags() {
    let mut info = Info::default();
    let experimental = info.experimental.get_or_insert_default();
    experimental.insert("terminal-results".to_owned(), true);
    experimental.insert("session-find".to_owned(), true);
    experimental.insert("client-mcp".to_owned(), false);

    config::apply_defaults(&mut info);
    assert!(
        info.experiment("terminal-results"),
        "explicit terminal-results=true should remain true"
    );
    assert!(
        info.experiment("session-find"),
        "other enabled experimental flags should be preserved"
    );
    assert!(
        !info.experiment("client-mcp"),
        "other disabled experimental flags should be preserved"
    );
    assert_eq!(
        info.experimental
            .as_ref()
            .and_then(|flags| flags.get("client-mcp"))
            .copied(),
        Some(false),
        "explicit false entry for other flags should remain present"
    );

    let resolved = Resolved::new(info, |_| None);
    assert!(
        resolved.info.experiment("terminal-results"),
        "Resolved config should preserve explicit terminal-results=true"
    );
    assert!(
        resolved.info.experiment("session-find"),
        "Resolved config should preserve other enabled flags"
    );
}

#[test]
fn config_defaults_inject_terminal_results_alongside_other_flags() {
    let mut info = Info::default();
    let experimental = info.experimental.get_or_insert_default();
    experimental.insert("session-find".to_owned(), true);
    experimental.insert("client-mcp".to_owned(), false);

    config::apply_defaults(&mut info);
    assert!(
        info.experiment("terminal-results"),
        "absent terminal-results should default to true even when other flags are set"
    );
    assert!(
        info.experiment("session-find"),
        "existing enabled flags should be preserved"
    );
    assert_eq!(
        info.experimental
            .as_ref()
            .and_then(|flags| flags.get("client-mcp"))
            .copied(),
        Some(false),
        "existing disabled flags should be preserved"
    );
}

#[test]
fn config_defaults_seed_missing_cli_json_and_survive_unrelated_writes() {
    let dir = TempDir::new("missing");
    let paths = dir.paths();
    let cli_config = CliConfig::with_content(&paths, None);
    assert!(
        !cli_config.path().exists(),
        "cli.json should not exist before seeding"
    );

    let info = config::load_with_defaults(&cli_config);
    assert!(
        info.experiment("terminal-results"),
        "load_with_defaults should enable terminal-results when cli.json is missing"
    );
    assert!(
        cli_config.path().exists(),
        "load_with_defaults should persist cli.json when terminal-results was absent"
    );

    let reloaded = cli_config.reload().expect("reload seeded cli.json");
    assert!(
        reloaded.experiment("terminal-results"),
        "reloaded cli.json should keep terminal-results=true"
    );

    let updated = cli_config
        .update(|draft| draft.animations = Some(false))
        .expect("write unrelated setting to cli.json");
    assert_eq!(
        updated.animations,
        Some(false),
        "unrelated setting update should be applied"
    );
    assert!(
        updated.experiment("terminal-results"),
        "unrelated setting update must preserve seeded terminal-results=true"
    );

    let after_write = cli_config.reload().expect("reload after unrelated write");
    assert_eq!(
        after_write.animations,
        Some(false),
        "reloaded config should keep unrelated setting"
    );
    assert!(
        after_write.experiment("terminal-results"),
        "reload after unrelated write must keep terminal-results=true"
    );
}

#[test]
fn config_defaults_seed_existing_cli_json_preserving_comments_and_keys() {
    let dir = TempDir::new("existing-comments");
    let paths = dir.paths();
    let cli_config = CliConfig::with_content(&paths, None);
    let initial = "{\n  // User comment must survive seeding\n  \"animations\": false,\n  \"experimental\": {\n    \"session-find\": true\n  }\n}\n";
    write_file(cli_config.path(), initial);

    let info = config::load_with_defaults(&cli_config);
    assert!(
        info.experiment("terminal-results"),
        "missing terminal-results should be seeded into existing cli.json"
    );
    assert!(
        info.experiment("session-find"),
        "existing experimental flags should be preserved"
    );
    assert_eq!(
        info.animations,
        Some(false),
        "existing top-level settings should be preserved"
    );

    let persisted = fs::read_to_string(cli_config.path()).expect("read updated cli.json");
    assert!(
        persisted.contains("// User comment must survive seeding"),
        "JSONC comments must be preserved when seeding terminal-results, got:\n{persisted}"
    );
    assert!(
        persisted.contains("\"animations\": false"),
        "existing top-level keys must be preserved, got:\n{persisted}"
    );
    assert!(
        persisted.contains("\"session-find\": true"),
        "existing experimental keys must be preserved, got:\n{persisted}"
    );

    let reloaded = cli_config.reload().expect("reload updated cli.json");
    assert!(
        reloaded.experiment("terminal-results"),
        "reloaded existing cli.json should keep terminal-results=true"
    );
    assert!(
        reloaded.experiment("session-find"),
        "reloaded existing cli.json should keep other experimental flags"
    );
    assert_eq!(
        reloaded.animations,
        Some(false),
        "reloaded existing cli.json should keep other settings"
    );
}

#[test]
fn config_defaults_do_not_rewrite_explicit_false_in_cli_json() {
    let dir = TempDir::new("explicit-false");
    let paths = dir.paths();
    let cli_config = CliConfig::with_content(&paths, None);
    let initial =
        "{\n  // explicit user opt-out\n  \"experimental\": { \"terminal-results\": false }\n}\n";
    write_file(cli_config.path(), initial);

    let info = config::load_with_defaults(&cli_config);
    assert!(
        !info.experiment("terminal-results"),
        "explicit terminal-results=false in cli.json must be honored"
    );

    let after = fs::read_to_string(cli_config.path()).expect("read cli.json after load");
    assert_eq!(
        after, initial,
        "cli.json with explicit terminal-results=false must remain byte-for-byte unchanged"
    );
}

#[test]
fn config_defaults_do_not_rewrite_explicit_true_in_cli_json() {
    let dir = TempDir::new("explicit-true");
    let paths = dir.paths();
    let cli_config = CliConfig::with_content(&paths, None);
    let initial =
        "{\n  // explicit user opt-in\n  \"experimental\": { \"terminal-results\": true }\n}\n";
    write_file(cli_config.path(), initial);

    let info = config::load_with_defaults(&cli_config);
    assert!(
        info.experiment("terminal-results"),
        "explicit terminal-results=true in cli.json must be honored"
    );

    let after = fs::read_to_string(cli_config.path()).expect("read cli.json after load");
    assert_eq!(
        after, initial,
        "cli.json with explicit terminal-results=true must remain byte-for-byte unchanged"
    );
}

#[test]
fn config_defaults_respect_env_overlay_without_writing_cli_json() {
    let dir = TempDir::new("env-overlay");
    let paths = dir.paths();
    let cli_config = CliConfig::with_content(
        &paths,
        Some(r#"{"experimental":{"terminal-results":false}}"#),
    );
    assert!(
        !cli_config.path().exists(),
        "cli.json should not exist before load"
    );

    let info = config::load_with_defaults(&cli_config);
    assert!(
        !info.experiment("terminal-results"),
        "env overlay setting terminal-results=false must be respected"
    );
    assert!(
        !cli_config.path().exists(),
        "env overlay setting terminal-results must not create cli.json"
    );
}

#[test]
fn config_defaults_fall_back_on_malformed_cli_json() {
    let dir = TempDir::new("malformed");
    let paths = dir.paths();
    let cli_config = CliConfig::with_content(&paths, None);
    let broken = "{ not valid json\n";
    write_file(cli_config.path(), broken);

    let fallback = config::load_with_defaults(&cli_config);
    assert!(
        fallback.experiment("terminal-results"),
        "malformed cli.json should fall back to in-memory terminal-results=true"
    );
    assert_eq!(
        fs::read_to_string(cli_config.path()).expect("read malformed cli.json"),
        broken,
        "malformed cli.json must not be overwritten"
    );

    let with_overlay = CliConfig::with_content(
        &paths,
        Some(r#"{"experimental":{"terminal-results":false}}"#),
    );
    let overlay_fallback = config::load_with_defaults(&with_overlay);
    assert!(
        !overlay_fallback.experiment("terminal-results"),
        "malformed cli.json fallback must preserve env overlay terminal-results=false"
    );
}
