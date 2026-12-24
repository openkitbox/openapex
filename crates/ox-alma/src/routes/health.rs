//! `GET /api/health` — satisfies both desktop-native's sidecar probe and
//! iOS/Android pairing identity lookup.

use salvo::prelude::*;
use sha1::{Digest, Sha1};

use crate::types::HealthInfo;

#[handler]
pub async fn get_health(res: &mut Response) {
    let uid = current_uid();
    let data_dir = ox_core::config::ox_home().to_string_lossy().into_owned();
    let host = hostname_label();
    let device_id = stable_device_id(&host, &data_dir);
    let version = env!("CARGO_PKG_VERSION").to_owned();

    res.render(Json(HealthInfo {
        status: "ok",
        uid,
        version: format!("ox-alma-{version}"),
        go_version: "ox-rust",
        device_id,
        name: format!("ox ({host})"),
        data_dir,
        no_display: true,
    }));
}

fn current_uid() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no arguments or memory preconditions.
        unsafe { libc::geteuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

fn hostname_label() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("HOST"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "localhost".to_owned())
}

fn stable_device_id(host: &str, data_dir: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(b"ox-alma:");
    hasher.update(host.as_bytes());
    hasher.update(b":");
    hasher.update(data_dir.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    format!("ox-{hex}")
}
