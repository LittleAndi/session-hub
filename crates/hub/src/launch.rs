//! The command line for one Claude Code session that the hub talks to over stdin and stdout.
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use uuid::Uuid;

/// Variables that would change how a session runs. An API key would outrank the subscription's sign-in.
const REMOVED: [&str; 4] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDECODE",
    "NO_COLOR",
];

pub struct Launch<'a> {
    pub claude: &'a Path,
    pub session: Uuid,
    /// Whether Claude has a transcript for the session already.
    pub resume: bool,
    pub name: &'a str,
    pub folder: &'a Path,
    /// Other folders that it may read and work in.
    pub more_folders: &'a [PathBuf],
    pub model: &'a str,
    pub permission_mode: &'a str,
    /// The role's instructions. In a file, since claude.cmd can't take line breaks in an argument.
    pub role_file: &'a Path,
    /// The hub's own tools. In a file, so that its token stays off the command line.
    pub mcp_file: &'a Path,
}

impl Launch<'_> {
    pub fn command(&self) -> Command {
        let mut c = Command::new(self.claude);
        if !self.more_folders.is_empty() {
            // It takes everything up to the next flag.
            c.arg("--add-dir").args(self.more_folders);
        }
        c.args(["-p", "--verbose", "--include-partial-messages"])
            .args(["--input-format", "stream-json"])
            .args(["--output-format", "stream-json"])
            // Permission requests and questions come to the hub as messages.
            .args(["--permission-prompt-tool", "stdio"])
            .args(["--permission-mode", self.permission_mode])
            .args(["--model", self.model])
            .args(["--name", self.name])
            .args(["--allowedTools", "mcp__hub"])
            .arg("--append-system-prompt-file")
            .arg(self.role_file)
            .arg("--mcp-config")
            .arg(self.mcp_file)
            .arg(if self.resume {
                "--resume"
            } else {
                "--session-id"
            })
            .arg(self.session.to_string())
            .current_dir(self.folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for k in REMOVED {
            c.env_remove(k);
        }
        hide_console(&mut c);
        c
    }
}

pub fn hide_console(c: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let _ = c;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(resume: bool) -> Command {
        Launch {
            claude: Path::new("claude"),
            session: Uuid::nil(),
            resume,
            name: "orchestrator",
            folder: Path::new("."),
            more_folders: &[],
            model: "sonnet",
            permission_mode: "manual",
            role_file: Path::new("role.txt"),
            mcp_file: Path::new("mcp.json"),
        }
        .command()
    }

    #[test]
    fn runs_on_the_subscription() {
        let c = command(false);
        for k in ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"] {
            assert!(c.get_envs().any(|(n, v)| n == k && v.is_none()), "{k}");
        }
        // --bare ignores the subscription's sign-in.
        assert!(c.get_args().all(|a| a != "--bare"));
    }

    #[test]
    fn resumes_only_a_known_session() {
        let last_two = |c: Command| -> Vec<String> {
            let a: Vec<_> = c.get_args().map(|a| a.to_string_lossy().into()).collect();
            a[a.len() - 2..].to_vec()
        };
        let id = Uuid::nil().to_string();
        assert_eq!(last_two(command(false)), ["--session-id", &id]);
        assert_eq!(last_two(command(true)), ["--resume", &id]);
    }
}
