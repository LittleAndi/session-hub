//! What the window needs to know about a session, apart from its conversation.
use crate::conversation::Item;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Talks to the person, plans, and starts the other two.
    Orchestrator,
    /// Builds one thing.
    Delivery,
    /// Finds something out and changes nothing.
    Exploration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// No process. The next message starts one.
    Stopped,
    Idle,
    Working,
    /// Something in `needs` waits for the person.
    Waiting,
    /// Open in a terminal, so the hub leaves it alone.
    Terminal,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub name: String,
    pub role: Role,
    /// The orchestrator that started it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub state: State,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<Need>,
}

/// A permission request, or a question when the tool is `AskUserQuestion`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Need {
    /// Claude Code's id for the request. The answer carries it.
    pub id: String,
    pub tool: String,
    pub input: Value,
}

impl Need {
    pub fn is_question(&self) -> bool {
        self.tool == "AskUserQuestion"
    }
}

/// What the hub tells a window. Applied in order they give the hub's own view.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "update", rename_all = "lowercase")]
pub enum Update {
    /// A whole session. It replaces what was known about it.
    Whole {
        session: Session,
        items: Vec<Item>,
        live: String,
    },
    /// Something other than the conversation changed.
    Changed { session: Session },
    /// More of a conversation. The live text is part of it now, so it starts over from nothing.
    Items { id: String, items: Vec<Item> },
    /// More of the text that Claude is writing.
    Live { id: String, more: String },
}
