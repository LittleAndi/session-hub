#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//! The program. So far it opens a window that says whether Claude Code was found.
#[allow(dead_code)] // the conversation view will use it
mod markdown;

use hub_core::claude::claude_path;

slint::include_modules!();

fn main() -> Result<(), slint::PlatformError> {
    let app = App::new()?;
    app.set_version(env!("CARGO_PKG_VERSION").into());
    app.set_claude(match claude_path() {
        Some(p) => format!("Claude Code: {}", p.display()).into(),
        None => "Claude Code was not found on PATH.".into(),
    });
    app.run()
}
