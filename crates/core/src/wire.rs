//! What the window and the hub say to each other: one JSON object per line, over a local socket.
//!
//! The window's first line is the token from `hub.json`. The hub answers `Hello`, then sends every session whole and
//! every change after that. Each request gets a reply with its number.
use crate::session::{Role, Update};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// How to reach the running hub. A program needs to read the person's own files to know it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Address {
    pub port: u16,
    pub token: String,
}

/// The file with the `Address`, in the hub's own folder.
pub const ADDRESS_FILE: &str = "hub.json";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NewSession {
    pub name: String,
    pub role: Role,
    pub parent: Option<String>,
    pub folder: PathBuf,
    pub model: String,
    pub permission_mode: String,
    /// What it was started to do. Empty for one that the person started.
    pub brief: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "ask", rename_all = "lowercase")]
pub enum Request {
    /// The reply has the new session's id.
    Create(NewSession),
    /// The reply means that the hub has the text, and shows it in the conversation.
    Send { session: String, text: String },
    /// Answer something in a session's `needs`.
    Answer {
        session: String,
        need: String,
        answer: Answer,
    },
    /// Stop what a session is doing, but keep it running.
    Interrupt { session: String },
    /// End a session's process. The next message starts it again.
    Stop { session: String },
    /// Only to hear that the hub still listens.
    Ping,
    /// End every session and the hub.
    Quit,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Answer {
    /// This once.
    Allow,
    /// Also for a question that the person doesn't want to answer.
    Refuse,
    /// The question's own text, and what was picked or written. Several choices are joined with a comma, which is
    /// how Claude Code wants them.
    Choose(BTreeMap<String, String>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Numbered {
    pub n: u64,
    #[serde(flatten)]
    pub request: Request,
}

/// What came of a request: an id where there is one, or what went wrong in words for the person.
pub type Outcome = Result<Option<String>, String>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FromHub {
    /// The hub's version, which can be another than the window's after an update.
    Hello(String),
    Update(Update),
    Reply(u64, Outcome),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn survives_the_trip() {
        for request in [
            Request::Ping,
            Request::Send {
                session: "s".into(),
                text: "två\nrader".into(),
            },
            Request::Answer {
                session: "s".into(),
                need: "n".into(),
                answer: Answer::Choose([("Which?".into(), "A, B".into())].into()),
            },
            Request::Create(NewSession {
                name: "n".into(),
                role: Role::Delivery,
                parent: None,
                folder: "C:\\a b".into(),
                model: "sonnet".into(),
                permission_mode: "auto".into(),
                brief: String::new(),
            }),
        ] {
            let sent = Numbered { n: 7, request };
            let line = serde_json::to_string(&sent).unwrap();
            assert!(!line.contains('\n'));
            assert_eq!(serde_json::from_str::<Numbered>(&line).unwrap(), sent);
        }
        for reply in [
            FromHub::Hello("0.1.0".into()),
            FromHub::Reply(1, Ok(None)),
            FromHub::Reply(2, Err("no".into())),
        ] {
            let line = serde_json::to_string(&reply).unwrap();
            assert_eq!(serde_json::from_str::<FromHub>(&line).unwrap(), reply);
        }
    }
}
