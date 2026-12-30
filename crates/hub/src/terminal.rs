//! A session outside the hub, in a terminal of the person's own.
use crate::launch::{hide_console, without_key};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::time::Duration;

/// What to run in a terminal to go on with a conversation there. The hub says it, and the window runs it, since only
/// the program that the person works in can bring a new window to the front.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InTerminal {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub folder: PathBuf,
    /// Another folder than `~/.claude`, for tests.
    pub config: Option<PathBuf>,
}

impl InTerminal {
    pub fn open(&self) -> io::Result<()> {
        // Windows Terminal opens a tab in the window that was used last.
        let tried = if cfg!(windows) {
            self.start(self.command("wt.exe", &["-w", "0", "new-tab", "-d"], ";"))
        } else {
            self.start(self.command("xterm", &["-e"], ""))
        };
        match tried {
            Err(e) if cfg!(windows) && e.kind() == io::ErrorKind::NotFound => {
                self.start(self.console())
            }
            other => other,
        }
    }

    /// `special` is what the terminal would read as its own in an argument.
    fn command(&self, terminal: &str, before: &[&str], special: &str) -> Command {
        let plain = |t: &str| match special {
            "" => t.to_string(),
            _ => t.replace(special, &format!("\\{special}")),
        };
        let mut c = Command::new(terminal);
        c.args(before);
        if before.last() == Some(&"-d") {
            c.arg(plain(&self.folder.to_string_lossy()));
        }
        c.arg(plain(&self.program.to_string_lossy()));
        c.args(self.args.iter().map(|a| plain(a)));
        c
    }

    /// A console window of its own, where Windows Terminal isn't installed.
    fn console(&self) -> Command {
        let mut c = Command::new(&self.program);
        c.args(&self.args);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c.creation_flags(0x0000_0010); // CREATE_NEW_CONSOLE
        }
        c
    }

    fn start(&self, mut c: Command) -> io::Result<()> {
        without_key(&mut c);
        if let Some(config) = &self.config {
            c.env("CLAUDE_CONFIG_DIR", config);
        }
        let mut child = c.current_dir(&self.folder).spawn()?;
        // Nobody asks how it ended, but on Linux it stays in the list of processes until someone has.
        std::thread::spawn(move || child.wait());
        Ok(())
    }
}

/// Whether any Claude Code on this computer has the conversation open. One that still asks whether it may trust a
/// folder isn't counted, since it hasn't opened it yet.
pub fn is_open(
    claude: &Path,
    config: Option<&Path>,
    session: &str,
    patience: Duration,
) -> Result<bool, String> {
    let mut c = Command::new(claude);
    c.args(["agents", "--json", "--all"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    without_key(&mut c);
    hide_console(&mut c);
    if let Some(config) = config {
        c.env("CLAUDE_CONFIG_DIR", config);
    }
    let unknown =
        || String::from("Claude Code could not say whether the terminal has closed. Try again.");
    let mut child = c.spawn().map_err(|_| unknown())?;
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let mut all = vec![];
        let _ = stdout.read_to_end(&mut all);
        let _ = tx.send(all);
    });
    let all = rx.recv_timeout(patience);
    let _ = child.kill();
    let _ = child.wait();
    let all: Vec<Value> = all
        .ok()
        .and_then(|a| serde_json::from_slice(&a).ok())
        .ok_or_else(unknown)?;
    let mut all = all.iter();
    Ok(all.any(|s| s["sessionId"] == session && s["pid"].is_u64()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_terminal_does_not_split_the_command() {
        let it = InTerminal {
            program: "claude".into(),
            args: vec!["--add-dir".into(), "C:\\a;b".into()],
            folder: "C:\\c;d".into(),
            config: None,
        };
        let c = it.command("wt.exe", &["new-tab", "-d"], ";");
        let args: Vec<_> = c.get_args().map(|a| a.to_string_lossy()).collect();
        assert_eq!(
            args,
            [
                "new-tab",
                "-d",
                "C:\\c\\;d",
                "claude",
                "--add-dir",
                "C:\\a\\;b"
            ]
        );
    }
}
