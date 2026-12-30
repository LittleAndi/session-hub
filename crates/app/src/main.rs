#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//! The program. So far it opens a window that says whether Claude Code was found.
//! `session-hub --samples [name]` shows made-up conversations instead, for working on the window.
#[allow(dead_code)] // the conversation view will use it
mod markdown;
mod samples;

use hub_core::claude::claude_path;
use hub_core::conversation::Item;
use samples::Sample;
use slint::{ModelRc, VecModel};
use std::rc::Rc;

slint::include_modules!();

fn main() -> Result<(), slint::PlatformError> {
    let app = App::new()?;
    app.set_version(env!("CARGO_PKG_VERSION").into());
    app.set_claude(match claude_path() {
        Some(p) => format!("Claude Code: {}", p.display()).into(),
        None => "Claude Code was not found on PATH.".into(),
    });
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("--samples") {
        show_samples(&app, args.next());
    }
    app.run()
}

fn show_samples(app: &App, name: Option<String>) {
    let all = Rc::new(samples::samples());
    let rows: Vec<SessionRow> = all.iter().map(session_row).collect();
    app.set_sessions(ModelRc::new(VecModel::from(rows)));
    let weak = app.as_weak();
    let choose = move |i: i32| {
        let (Some(app), Some(s)) = (weak.upgrade(), all.get(i as usize)) else {
            return;
        };
        let rows: Vec<ItemRow> = s.items.iter().map(item_row).collect();
        app.set_selected(i);
        app.set_items(ModelRc::new(VecModel::from(rows)));
    };
    let first = index_of(app, name.as_deref());
    choose(first);
    app.on_choose(choose);
}

/// The session with this name, or the first one.
fn index_of(app: &App, name: Option<&str>) -> i32 {
    use slint::Model;
    let at = app
        .get_sessions()
        .iter()
        .position(|s| Some(s.name.as_str()) == name);
    at.unwrap_or(0) as i32
}

fn session_row(s: &Sample) -> SessionRow {
    SessionRow {
        name: s.session.name.as_str().into(),
        about: format!("{:?}, {:?}", s.session.role, s.session.state).into(),
        child: s.session.parent.is_some(),
    }
}

fn item_row(i: &Item) -> ItemRow {
    /// More than this of one text would be slow to draw.
    const SHOWN: usize = 4000;
    ItemRow {
        label: format!("{:?} {}", i.kind, i.title).trim_end().into(),
        text: i.text.chars().take(SHOWN).collect::<String>().into(),
    }
}
