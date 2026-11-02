//! Per-user data locations.

use std::path::{Path, PathBuf};

/// `$XDG_DATA_HOME/okfc` (or `~/.local/share/okfc`).
pub fn data_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("okfc")
}

/// `$XDG_CONFIG_HOME/okfc` (or `~/.config/okfc`).
pub fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("okfc")
}

/// Save-state file of a ROM: `<data>/states/<sha1>.okst`.
pub fn state_path(data_dir: &Path, sha1_hex: &str) -> PathBuf {
    data_dir.join("states").join(format!("{sha1_hex}.okst"))
}

/// Cheat list of a ROM: `<data>/cheats/<sha1>.json`.
pub fn cheats_path(data_dir: &Path, sha1_hex: &str) -> PathBuf {
    data_dir.join("cheats").join(format!("{sha1_hex}.json"))
}

/// Default input movie of a ROM: `<data>/movies/<sha1>.okmv`.
pub fn movie_path(data_dir: &Path, sha1_hex: &str) -> PathBuf {
    data_dir.join("movies").join(format!("{sha1_hex}.okmv"))
}
