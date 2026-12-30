//! What a conversation consists of, read from Claude Code's stream or from a transcript file.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::BufRead;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    User,
    Assistant,
    /// A tool call.
    Tool,
    /// What a tool call returned.
    Result,
    /// A message between an orchestrator and one of its sessions.
    Report,
    /// Something the hub noted, such as an answered permission.
    Note,
    Error,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub kind: Kind,
    /// A tool's name, or what an error is about.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    pub text: String,
    /// Ties a tool's result to its call.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tool_id: String,
}

impl Item {
    pub fn new(kind: Kind, title: &str, text: impl Into<String>) -> Self {
        Item {
            kind,
            title: title.into(),
            text: text.into(),
            tool_id: String::new(),
        }
    }

    fn with_tool(self, id: &Value) -> Self {
        Item {
            tool_id: id.as_str().unwrap_or("").into(),
            ..self
        }
    }
}

/// Items in one line of the stream or of a transcript, which use the same message shape.
/// A subagent's lines give none: they belong to the tool call that started it.
pub fn items_of(line: &Value) -> Vec<Item> {
    let kind = match line["type"].as_str() {
        Some("user") => Kind::User,
        Some("assistant") => Kind::Assistant,
        _ => return vec![],
    };
    if line["isMeta"] == true
        || line["isSidechain"] == true
        || !line["parent_tool_use_id"].is_null()
    {
        return vec![];
    }
    let content = &line["message"]["content"];
    // The stream and the transcript spell it differently.
    if line["is_api_error_message"] == true || line["isApiErrorMessage"] == true {
        return vec![Item::new(
            Kind::Error,
            "The turn failed",
            result_text(content),
        )];
    }
    if let Some(t) = content.as_str() {
        return text_item(kind, t).into_iter().collect();
    }
    let blocks = content.as_array().into_iter().flatten();
    blocks.filter_map(|b| item_of_block(kind, b)).collect()
}

fn item_of_block(kind: Kind, b: &Value) -> Option<Item> {
    match b["type"].as_str()? {
        "text" => text_item(kind, b["text"].as_str()?),
        "tool_use" => {
            let name = b["name"].as_str().unwrap_or("tool");
            let text = describe_tool(name, &b["input"]);
            Some(Item::new(Kind::Tool, name, text).with_tool(&b["id"]))
        }
        "tool_result" => {
            let title = if b["is_error"] == true { "failed" } else { "" };
            let text = result_text(&b["content"]);
            Some(Item::new(Kind::Result, title, text.trim_end()).with_tool(&b["tool_use_id"]))
        }
        _ => None,
    }
}

fn text_item(kind: Kind, t: &str) -> Option<Item> {
    let t = t.trim();
    if t.starts_with("[Request interrupted by user") {
        return Some(Item::new(Kind::Note, "", "Interrupted"));
    }
    // What a command such as a change of model says when it has run.
    let said = t.strip_prefix("<local-command-stdout>");
    if let Some(said) = said.and_then(|t| t.strip_suffix("</local-command-stdout>")) {
        return (!said.trim().is_empty()).then(|| Item::new(Kind::Note, "", said.trim()));
    }
    (!t.is_empty() && !t.starts_with("<system-reminder>")).then(|| Item::new(kind, "", t))
}

/// What a tool call does, in full enough form to decide on: the command, or the change as a diff.
pub fn describe_tool(name: &str, input: &Value) -> String {
    let s = |k: &str| input[k].as_str().unwrap_or("");
    let signed =
        |sign: char, t: &str| -> String { t.lines().map(|l| format!("{sign}{l}\n")).collect() };
    match name {
        "Bash" | "PowerShell" => s("command").into(),
        "Read" => s("file_path").into(),
        "Edit" => format!(
            "{}\n{}{}",
            s("file_path"),
            signed('-', s("old_string")),
            signed('+', s("new_string"))
        ),
        "Write" => format!("{}\n{}", s("file_path"), signed('+', s("content"))),
        _ => serde_json::to_string_pretty(input).unwrap_or_default(),
    }
}

fn result_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.into();
    }
    let parts = content.as_array().into_iter().flatten();
    let parts: Vec<String> = parts
        .map(|b| match b["type"].as_str() {
            Some("text") => b["text"].as_str().unwrap_or("").into(),
            Some(t) => format!("[{t}]"),
            None => String::new(),
        })
        .collect();
    parts.join("\n")
}

/// A whole transcript. Lines that aren't JSON are skipped, since the last one may be half written.
pub fn read_transcript(from: impl BufRead) -> Vec<Item> {
    from.split(b'\n')
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_slice(&l).ok())
        .flat_map(|v: Value| items_of(&v))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_and_tool_call() {
        let got = items_of(&json!({"type":"assistant","message":{"content":[
            {"type":"text","text":" hi "},
            {"type":"tool_use","id":"t1","name":"Edit",
             "input":{"file_path":"a","old_string":"x","new_string":"y\nz"}}]}}));
        assert_eq!(got[0], Item::new(Kind::Assistant, "", "hi"));
        assert_eq!(got[1].text, "a\n-x\n+y\n+z\n");
        assert_eq!(got[1].tool_id, "t1");
    }

    #[test]
    fn failed_result_keeps_its_call() {
        let got = items_of(&json!({"type":"user","message":{"content":[
            {"type":"tool_result","tool_use_id":"t1","is_error":true,
             "content":[{"type":"text","text":"bad"},{"type":"image"}]}]}}));
        assert_eq!(got[0].title, "failed");
        assert_eq!(got[0].text, "bad\n[image]");
        assert_eq!(got[0].tool_id, "t1");
    }

    #[test]
    fn what_claude_code_says_itself_is_not_the_persons_or_claudes() {
        let user = |t: &str| json!({"type":"user","message":{"content":t}});
        for (line, item) in [
            (
                json!({"type":"assistant","is_api_error_message":true,"message":{"content":[{"type":"text","text":"API Error: 400"}]}}),
                Item::new(Kind::Error, "The turn failed", "API Error: 400"),
            ),
            (
                user("[Request interrupted by user for tool use]"),
                Item::new(Kind::Note, "", "Interrupted"),
            ),
            (
                user("<local-command-stdout>Set model to opus</local-command-stdout>"),
                Item::new(Kind::Note, "", "Set model to opus"),
            ),
        ] {
            assert_eq!(items_of(&line), [item]);
        }
    }

    #[test]
    fn leaves_out_what_is_not_the_conversation() {
        for hidden in [
            json!({"type":"assistant","parent_tool_use_id":"t","message":{"content":"x"}}),
            json!({"type":"user","isMeta":true,"message":{"content":"x"}}),
            json!({"type":"user","message":{"content":"<system-reminder>x</system-reminder>"}}),
            json!({"type":"system","subtype":"init"}),
        ] {
            assert_eq!(items_of(&hidden), vec![], "{hidden}");
        }
    }

    #[test]
    fn transcript_with_a_half_written_line() {
        let file = "{\"type\":\"user\",\"message\":{\"content\":\"one\"}}\n\n{\"type\":\"us";
        let got = read_transcript(file.as_bytes());
        assert_eq!(got, vec![Item::new(Kind::User, "", "one")]);
    }
}
