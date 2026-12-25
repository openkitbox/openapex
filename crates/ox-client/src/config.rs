//! Default CLI configuration seeded by `ox-client`.
//!
//! Seeds ox's default experiment flags into `cli.json` once via
//! [`CliConfig::update`] when absent so `cli.json` stays the single source of
//! truth across startup, settings edits, and live reloads. Explicit user
//! settings and environment overlays are preserved without rewriting the file;
//! if `cli.json` cannot be updated, ox warns on stderr and falls back to the
//! in-memory default.

use opencode_local::cli_config::CliConfig;
use opencode_local::cli_config::Info;

/// Upstream experiment enabling terminal result badges for unread completions
/// and errors.
const TERMINAL_RESULTS: &str = "terminal-results";

/// Layers ox client defaults onto `info`, keeping any explicit user setting.
pub(crate) fn apply_defaults(info: &mut Info) {
    info.experimental
        .get_or_insert_default()
        .entry(TERMINAL_RESULTS.to_owned())
        .or_insert(true);
}

/// Loads `cli_config`, seeding missing ox defaults into `cli.json` once.
///
/// When `cli.json` cannot be updated (for example, malformed JSON or a
/// read-only directory), logs a warning to stderr and falls back to the
/// in-memory defaults so startup still succeeds.
#[must_use]
pub(crate) fn load_with_defaults(cli_config: &CliConfig) -> Info {
    match cli_config.update(apply_defaults) {
        Ok(info) => info,
        Err(error) => {
            eprintln!(
                "opencode: could not persist default {TERMINAL_RESULTS} in {}: {error}; using in-memory default",
                cli_config.path().display()
            );
            let mut info = cli_config.get().unwrap_or_default();
            apply_defaults(&mut info);
            info
        }
    }
}
