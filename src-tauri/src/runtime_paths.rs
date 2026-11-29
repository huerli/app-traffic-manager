//! Platform paths shared by the daemon, dashboard, and installers.

use std::{
    collections::HashSet,
    env,
    path::PathBuf,
};
#[cfg(unix)]
use std::path::Path;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub const APP_NAMES: &[&str] = &[
    "io.github.clash-verge-rev.clash-verge-rev",
    "io.github.clash-verge-rev.clash-verge",
    "clash-verge",
];

pub fn platform_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else {
        "Linux"
    }
}

pub fn home_dir() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

pub fn default_data_dir() -> PathBuf {
    if let Ok(value) = env::var("FLOW_DATA_DIR") {
        if !value.trim().is_empty() {
            return PathBuf::from(value);
        }
    }
    if cfg!(target_os = "windows") {
        let local = env::var("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home_dir().join("AppData").join("Local"));
        local.join("RustDeskClashBypass")
    } else if cfg!(target_os = "macos") {
        home_dir()
            .join("Library")
            .join("Application Support")
            .join("RustDeskClashBypass")
    } else {
        let xdg = env::var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home_dir().join(".local").join("share"));
        xdg.join("rustdesk-clash-bypass")
    }
}

pub fn clash_roots() -> Vec<PathBuf> {
    let mut raw = Vec::new();
    if cfg!(target_os = "windows") {
        raw.push(
            env::var("APPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|_| home_dir().join("AppData").join("Roaming")),
        );
        raw.push(
            env::var("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|_| home_dir().join("AppData").join("Local")),
        );
    } else if cfg!(target_os = "macos") {
        raw.push(home_dir().join("Library").join("Application Support"));
    } else {
        raw.push(
            env::var("XDG_DATA_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|_| home_dir().join(".local").join("share")),
        );
        raw.push(
            env::var("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|_| home_dir().join(".config")),
        );
    }
    dedup_paths(raw)
}

pub fn rustdesk_logs() -> Vec<PathBuf> {
    if cfg!(target_os = "windows") {
        let app = env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home_dir().join("AppData").join("Roaming"));
        let local = env::var("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home_dir().join("AppData").join("Local"));
        let win = env::var("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("C:/Windows"));
        vec![
            app.join("RustDesk").join("log"),
            local.join("RustDesk").join("log"),
            win.join("ServiceProfiles/LocalService/AppData/Roaming/RustDesk/log"),
            win.join("System32/config/systemprofile/AppData/Roaming/RustDesk/log"),
        ]
    } else if cfg!(target_os = "macos") {
        vec![
            home_dir().join("Library/Logs/RustDesk"),
            PathBuf::from("/var/root/Library/Logs/RustDesk"),
        ]
    } else {
        vec![
            home_dir().join(".local/share/logs/RustDesk"),
            home_dir().join(".local/share/rustdesk/log"),
            home_dir().join(".var/app/com.rustdesk.RustDesk/data/logs/RustDesk"),
            PathBuf::from("/root/.local/share/logs/RustDesk"),
        ]
    }
}

pub fn rustdesk_configs() -> Vec<PathBuf> {
    if cfg!(target_os = "windows") {
        let app = env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home_dir().join("AppData").join("Roaming"));
        let win = env::var("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("C:/Windows"));
        vec![
            app.join("RustDesk/config/RustDesk2.toml"),
            win.join("ServiceProfiles/LocalService/AppData/Roaming/RustDesk/config/RustDesk2.toml"),
            win.join("System32/config/systemprofile/AppData/Roaming/RustDesk/config/RustDesk2.toml"),
        ]
    } else if cfg!(target_os = "macos") {
        vec![
            home_dir().join("Library/Preferences/com.carriez.RustDesk/RustDesk2.toml"),
            PathBuf::from("/var/root/Library/Preferences/com.carriez.RustDesk/RustDesk2.toml"),
        ]
    } else {
        let xdg = env::var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home_dir().join(".config"));
        vec![
            xdg.join("rustdesk/RustDesk2.toml"),
            home_dir().join(".var/app/com.rustdesk.RustDesk/config/rustdesk/RustDesk2.toml"),
        ]
    }
}

#[cfg(unix)]
pub fn socket_candidates(config_unix: Option<&str>, clash: &Path) -> Vec<PathBuf> {
    let uid = unsafe { libc_getuid() };
    let mut raw = vec![
        PathBuf::from(format!("/run/clash-verge-service/users/{uid}/verge-mihomo.sock")),
        PathBuf::from(format!("/var/run/clash-verge-service/users/{uid}/verge-mihomo.sock")),
    ];
    if let Some(p) = config_unix {
        if !p.trim().is_empty() {
            raw.push(PathBuf::from(p));
        }
    }
    raw.push(clash.join("verge-mihomo.sock"));
    if cfg!(target_os = "macos") {
        raw.push(env::temp_dir().join("verge-mihomo.sock"));
        raw.push(PathBuf::from("/tmp/verge/verge-mihomo.sock"));
    }
    dedup_paths(raw)
}

#[cfg(unix)]
extern "C" {
    #[link_name = "getuid"]
    fn libc_getuid() -> u32;
}

pub fn canonical_match(value: &str, kind: &str) -> String {
    if cfg!(target_os = "windows") {
        if kind == "PROCESS-PATH" {
            let mut normalized = value.replace('/', "\\").to_lowercase();
            while normalized.contains("\\\\") && !normalized.starts_with("\\\\") {
                normalized = normalized.replace("\\\\", "\\");
            }
            normalized
        } else {
            value.to_lowercase()
        }
    } else {
        value.to_string()
    }
}

fn dedup_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in paths {
        if seen.insert(p.clone()) {
            out.push(p);
        }
    }
    out
}
