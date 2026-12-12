//! The OpenCode managed-service discovery contract.
//!
//! A client locates a running server by resolving the release channel's config
//! and state paths and then reading the registration file it wrote. Only that
//! read side lives here: the server's config creation, registration writing,
//! ownership monitoring, and port selection stay in `ox_server::service`, so a
//! client crate can discover the service without linking the server stack.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::Serialize;

/// Paths used by the OpenCode service contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServicePaths {
    pub config_dir: PathBuf,
    pub config_path: PathBuf,
    pub registration_path: PathBuf,
}

/// The registration file read by OpenCode clients and the ownership watcher.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registration {
    pub id: String,
    pub version: String,
    pub url: String,
    pub pid: u32,
    pub password: String,
}

impl std::fmt::Debug for Registration {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Registration")
            .field("id", &self.id)
            .field("version", &self.version)
            .field("url", &self.url)
            .field("pid", &self.pid)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

/// Resolve OpenCode's config and state paths using the process XDG settings.
#[must_use]
pub fn service_paths(
    home: &Path,
    config_root: Option<&Path>,
    state_root: Option<&Path>,
    channel: &str,
) -> ServicePaths {
    let config_env = std::env::var_os("XDG_CONFIG_HOME");
    let state_env = std::env::var_os("XDG_STATE_HOME");
    service_paths_with_env(
        home,
        config_root,
        state_root,
        channel,
        config_env.as_deref().map(Path::new),
        state_env.as_deref().map(Path::new),
    )
}

/// Resolve paths with explicit environment values; useful for isolated callers
/// and tests that must not mutate process-global environment variables.
#[must_use]
pub fn service_paths_with_env(
    home: &Path,
    config_root: Option<&Path>,
    state_root: Option<&Path>,
    channel: &str,
    xdg_config_home: Option<&Path>,
    xdg_state_home: Option<&Path>,
) -> ServicePaths {
    let config_root = config_root
        .or(xdg_config_home)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.join(".config"));
    let state_root = state_root
        .or(xdg_state_home)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.join(".local/state"));
    let filename = registration_filename(channel);
    ServicePaths {
        config_dir: config_root.join("opencode"),
        config_path: config_root.join("opencode").join(&filename),
        registration_path: state_root.join("opencode").join(filename),
    }
}

/// Resolve paths from the environment names used by OpenCode itself.
/// `OPENCODE_CONFIG_DIR` is already the `opencode` directory, unlike the XDG
/// roots accepted by [`service_paths_with_env`].
#[must_use]
pub fn service_paths_for_process(
    home: &Path,
    opencode_config_dir: Option<&Path>,
    xdg_config_home: Option<&Path>,
    xdg_state_home: Option<&Path>,
    channel: &str,
) -> ServicePaths {
    let config_dir = opencode_config_dir.map_or_else(
        || xdg_config_home.unwrap_or_else(|| Path::new("")).to_owned(),
        Path::to_path_buf,
    );
    let config_dir = if config_dir.as_os_str().is_empty() {
        home.join(".config/opencode")
    } else if opencode_config_dir.is_some() {
        config_dir
    } else {
        config_dir.join("opencode")
    };
    let state_root = xdg_state_home
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.join(".local/state"));
    let filename = registration_filename(channel);
    let config_path = config_dir.join(&filename);
    ServicePaths {
        config_dir,
        config_path,
        registration_path: state_root.join("opencode").join(filename),
    }
}

/// The registration filename a release channel uses: the release channels share
/// `service.json`, every other channel gets its own suffixed file.
fn registration_filename(channel: &str) -> String {
    let channel = safe_channel(channel);
    if matches!(channel.as_str(), "latest" | "dev" | "beta" | "next") {
        "service.json".to_owned()
    } else {
        format!("service-{channel}.json")
    }
}

/// The release channel this process runs as: `OPENCODE_CHANNEL`, else `latest`.
///
/// The server reads it for its default port and the client for its registration
/// file, so the variable name and the default live here only.
#[must_use]
pub fn channel_from_env() -> String {
    std::env::var("OPENCODE_CHANNEL").unwrap_or_else(|_| "latest".to_owned())
}

/// [`service_paths_for_process`] for this process's environment: `OPENCODE_CONFIG_DIR`,
/// `XDG_CONFIG_HOME` and `XDG_STATE_HOME`, plus the user home.
///
/// Every part of ox that has to find the managed service resolves it here, so
/// the variable names cannot drift between the server and its clients.
#[must_use]
pub fn service_paths_from_env(channel: &str) -> ServicePaths {
    let config_dir = std::env::var_os("OPENCODE_CONFIG_DIR");
    let xdg_config = std::env::var_os("XDG_CONFIG_HOME");
    let xdg_state = std::env::var_os("XDG_STATE_HOME");
    service_paths_for_process(
        &crate::paths::user_home(),
        config_dir.as_deref().map(Path::new),
        xdg_config.as_deref().map(Path::new),
        xdg_state.as_deref().map(Path::new),
        channel,
    )
}

fn safe_channel(channel: &str) -> String {
    let mut result = String::with_capacity(channel.len());
    for character in channel.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
            result.push(character);
        } else {
            result.push('-');
        }
    }
    if result.is_empty() {
        "latest".to_owned()
    } else {
        result
    }
}

/// Read and parse the registration file a server wrote for this channel.
pub fn read_registration(path: &Path) -> io::Result<Registration> {
    let bytes = fs::read(path)?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> PathBuf {
        Path::new("/home/tester").to_path_buf()
    }

    #[test]
    fn latest_channel_uses_the_plain_registration_filename() {
        let paths = service_paths_with_env(&home(), None, None, "latest", None, None);
        assert_eq!(
            paths.registration_path,
            Path::new("/home/tester/.local/state/opencode/service.json"),
            "the latest channel shares the release registration file"
        );
        assert_eq!(
            paths.config_path,
            Path::new("/home/tester/.config/opencode/service.json"),
            "config lives beside the registration, under the XDG config root"
        );
        assert_eq!(
            paths.config_dir,
            Path::new("/home/tester/.config/opencode"),
            "config_dir is the opencode directory itself, not its parent"
        );
    }

    #[test]
    fn dev_channel_shares_the_release_registration_filename() {
        let paths = service_paths_with_env(&home(), None, None, "dev", None, None);
        assert_eq!(
            paths.registration_path,
            Path::new("/home/tester/.local/state/opencode/service.json"),
            "dev must find the same registration a release server writes"
        );
    }

    #[test]
    fn custom_channels_get_a_channel_suffixed_registration_filename() {
        let paths = service_paths_with_env(&home(), None, None, "custom", None, None);
        assert_eq!(
            paths.registration_path,
            Path::new("/home/tester/.local/state/opencode/service-custom.json"),
            "an unrecognised channel gets its own registration file"
        );
        assert_eq!(
            paths.config_path,
            Path::new("/home/tester/.config/opencode/service-custom.json"),
            "config and registration filenames stay in step"
        );
    }

    #[test]
    fn process_paths_treat_the_config_dir_override_as_the_opencode_directory() {
        let config_dir = Path::new("/tmp/oc-config/opencode");
        let xdg_config = Path::new("/tmp/xdg-config");
        let xdg_state = Path::new("/tmp/xdg-state");
        let paths = service_paths_for_process(
            &home(),
            Some(config_dir),
            Some(xdg_config),
            Some(xdg_state),
            "latest",
        );
        assert_eq!(
            paths.config_dir, config_dir,
            "OPENCODE_CONFIG_DIR is already the opencode directory"
        );
        assert_eq!(
            paths.config_path,
            config_dir.join("service.json"),
            "the config file sits directly in the overridden directory"
        );
        assert_eq!(
            paths.registration_path,
            xdg_state.join("opencode").join("service.json"),
            "the state root still gains the opencode segment"
        );
    }

    #[test]
    fn read_registration_parses_a_written_file_and_rejects_garbage() {
        let dir =
            std::env::temp_dir().join(format!("ox-service-registration-{}", crate::id::id("t")));
        fs::create_dir_all(&dir).expect("the temporary registration directory must be creatable");
        let valid = dir.join("service.json");
        fs::write(
            &valid,
            br#"{"id":"reg-1","version":"local","url":"http://127.0.0.1:49374","pid":41234,"password":"secret"}"#,
        )
        .expect("the sample registration must be writable");
        let registration = read_registration(&valid).expect("a written registration must parse");
        assert_eq!(registration.id, "reg-1", "the id round-trips through JSON");
        assert_eq!(registration.pid, 41_234, "the pid round-trips through JSON");

        let garbage = dir.join("garbage.json");
        fs::write(&garbage, b"not json").expect("the garbage file must be writable");
        assert!(
            read_registration(&garbage).is_err(),
            "a malformed registration must surface as an error, not a panic"
        );
        assert!(
            read_registration(&dir.join("absent.json")).is_err(),
            "a missing registration must surface as an error, not a panic"
        );
        fs::remove_dir_all(&dir).expect("the temporary registration directory must be removable");
    }
}
