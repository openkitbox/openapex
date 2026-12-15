//! The ox managed-service discovery contract.
//!
//! A client locates a running server by resolving the ox home layout's config
//! and registration paths and then reading the registration file it wrote. Only
//! that read side lives here: the server's config creation, registration
//! writing, ownership monitoring, and port selection stay in
//! `ox_server::service`, so a client crate can discover the service without
//! linking the server stack.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::Serialize;

/// Paths used by the ox service contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServicePaths {
    pub config_path: PathBuf,
    pub registration_path: PathBuf,
}

/// The registration file read by ox clients and the ownership watcher.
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

/// Resolve the ox managed-service paths under `home`.
#[must_use]
pub fn service_paths_for(home: &Path) -> ServicePaths {
    ServicePaths {
        config_path: home.join("service.json"),
        registration_path: home.join("run").join("service.json"),
    }
}

/// Resolve the ox managed-service paths for this process's ox home.
#[must_use]
pub fn service_paths() -> ServicePaths {
    service_paths_for(&crate::paths::ox_home())
}

/// Read and parse the registration file a server wrote.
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
    fn paths_follow_the_ox_home_layout() {
        let paths = service_paths_for(&home());
        assert_eq!(
            paths.config_path,
            Path::new("/home/tester/service.json"),
            "service config lives at the ox home root beside ox.toml"
        );
        assert_eq!(
            paths.registration_path,
            Path::new("/home/tester/run/service.json"),
            "service registration lives in the ox home run directory"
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
