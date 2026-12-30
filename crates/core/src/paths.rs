//! Where the app keeps its own files.
use std::path::PathBuf;

/// `%LOCALAPPDATA%\SessionHub`, or the folder in `SESSION_HUB_DIR` for tests and trial runs.
pub fn data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("SESSION_HUB_DIR") {
        return d.into();
    }
    if let Some(d) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(d).join("SessionHub");
    }
    home().join(".session-hub")
}

pub fn home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_default()
}
