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
