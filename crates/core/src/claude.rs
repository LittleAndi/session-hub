//! Finding Claude Code and the transcripts it writes.
use crate::paths::home;
use std::path::{Path, PathBuf};

pub fn claude_path() -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["claude.exe", "claude.cmd"]
    } else {
        &["claude"]
    };
    find_on_path(names).or_else(|| {
        let p = home().join(".local").join("bin").join(names[0]);
        p.is_file().then_some(p)
    })
}

fn find_on_path(names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    // All folders for the first name before the second, so claude.exe wins over an npm claude.cmd.
    names.iter().find_map(|n| {
        std::env::split_paths(&path)
            .map(|d| d.join(n))
            .find(|p| p.is_file())
    })
}

/// Claude Code's folder with one sub-folder of transcripts per project.
pub fn projects_dir() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".claude"))
        .join("projects")
}

/// A session's transcript. It exists once Claude has seen the first message.
pub fn transcript_in(projects: &Path, session: &str) -> Option<PathBuf> {
    let name = format!("{session}.jsonl");
    std::fs::read_dir(projects)
        .ok()?
        .flatten()
        .map(|d| d.path().join(&name))
        .find(|p| p.is_file())
}
