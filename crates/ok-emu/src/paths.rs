//! Per-user locations: ok-emu's directories, in which every core has one of its own for the
//! user's data.

use std::path::{Path, PathBuf};

/// `$XDG_DATA_HOME/ok-emu` (or `~/.local/share/ok-emu`).
pub fn data_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ok-emu")
}

/// `$XDG_CONFIG_HOME/ok-emu` (or `~/.config/ok-emu`).
pub fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ok-emu")
}
