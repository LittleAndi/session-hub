//! What a session asks the person: a permission request, or questions with choices.
use crate::{Choice, Line, NeedView, Question, words};
use hub_core::conversation::describe_tool;
use hub_core::session::{Need, Session};
use hub_core::wire::Answer;
use serde_json::Value;
use slint::{Model, ModelRc, VecModel};
use std::collections::BTreeMap;
use std::rc::Rc;

/// The questions of one need, with what the person has picked and written so far.
pub type Questions = Rc<VecModel<Question>>;

pub fn questions(need: &Need) -> Questions {
    let all = need.input["questions"].as_array().into_iter().flatten();
    let s = |v: &Value, k: &str| v[k].as_str().unwrap_or("").into();
    let one = |q: &Value| Question {
        text: s(q, "question"),
        multi: q["multiSelect"] == true,
        options: model(
            q["options"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|o| Choice {
                    label: s(o, "label"),
                    about: s(o, "description"),
                    picked: false,
                }),
        ),
        other: Default::default(),
    };
    Rc::new(all.map(one).collect())
}

/// The person picked an option, or took it back.
pub fn pick(questions: &Questions, question: usize, option: usize) {
    let Some(q) = questions.row_data(question) else {
        return;
    };
    for (at, o) in q.options.iter().enumerate() {
        let picked = match at == option {
            true => !o.picked,
            // One answer replaces another.
            false => o.picked && q.multi,
        };
        q.options.set_row_data(at, Choice { picked, ..o });
    }
    if !q.multi && !q.other.is_empty() {
        let other = Default::default();
        questions.set_row_data(question, Question { other, ..q });
    }
}

/// The person writes an answer of their own.
pub fn write(questions: &Questions, question: usize, text: &str) {
    let Some(q) = questions.row_data(question) else {
        return;
    };
    if !q.multi && !text.is_empty() {
        for (at, o) in q.options.iter().enumerate().filter(|(_, o)| o.picked) {
            q.options.set_row_data(at, Choice { picked: false, ..o });
        }
    }
    let other = text.into();
    questions.set_row_data(question, Question { other, ..q });
}

/// What the person has answered, once every question has an answer.
pub fn answer(questions: &Questions) -> Option<Answer> {
    let one = |q: Question| {
        let picked = q.options.iter().filter(|o| o.picked).map(|o| o.label);
        let own = Some(q.other.trim().into()).filter(|t: &slint::SharedString| !t.is_empty());
        let all: Vec<_> = picked.chain(own).map(String::from).collect();
        (!all.is_empty()).then(|| (q.text.into(), all.join(", ")))
    };
    let all: Option<BTreeMap<String, String>> = questions.iter().map(one).collect();
    all.filter(|a| !a.is_empty()).map(Answer::Choose)
}

/// `more` is how many others wait in the same session.
pub fn view(session: &Session, need: &Need, questions: &Questions, more: usize) -> NeedView {
    let view = NeedView {
        id: need.id.as_str().into(),
        more: more as i32,
        questions: questions.clone().into(),
        ready: answer(questions).is_some(),
        ..Default::default()
    };
    if need.is_question() {
        return NeedView {
            title: format!("{} asks", session.name).into(),
            ..view
        };
    }
    let lines = lines(need);
    NeedView {
        title: format!(
            "{} {}",
            session.name,
            words::of_request(&need.tool, &need.input)
        )
        .into(),
        about: about(need).into(),
        rows: rows(&lines) as i32,
        lines: model(lines.into_iter()),
        ..view
    }
}

/// All of the command or change, since the person is about to allow it.
fn lines(need: &Need) -> Vec<Line> {
    let input = &need.input;
    let text = match need.tool.as_str() {
        "ExitPlanMode" => input["plan"].as_str().unwrap_or("").into(),
        _ => describe_tool(&need.tool, input),
    };
    let is_change = matches!(need.tool.as_str(), "Edit" | "Write");
    // A change begins with the path, which has its own place.
    let lines = text.lines().skip(usize::from(is_change));
    let sign = |l: &str| match l.chars().next() {
        Some('+') if is_change => 1,
        Some('-') if is_change => -1,
        _ => 0,
    };
    lines
        .map(|l| Line {
            sign: sign(l),
            text: l.into(),
        })
        .collect()
}

/// Roughly how many rows the lines take when the long ones are broken.
fn rows(lines: &[Line]) -> usize {
    let one = |l: &Line| l.text.chars().count().div_ceil(80).max(1);
    lines.iter().map(one).sum()
}

fn about(need: &Need) -> String {
    let input = &need.input;
    let s = |k: &str| input[k].as_str().filter(|t| !t.is_empty());
    let mut parts: Vec<&str> = vec![];
    parts.extend(match need.tool.as_str() {
        "Edit" | "Write" => s("file_path"),
        "Bash" | "PowerShell" => s("description"),
        _ => None,
    });
    for (key, text) in [
        ("replace_all", "Every place in the file."),
        ("run_in_background", "It runs on in the background."),
        ("dangerouslyDisableSandbox", "Outside the sandbox."),
    ] {
        parts.extend((input[key] == true).then_some(text));
    }
    parts.join("\n")
}

fn model<T: Clone + 'static>(all: impl Iterator<Item = T>) -> ModelRc<T> {
    ModelRc::new(all.collect::<VecModel<T>>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn need(tool: &str, input: Value) -> Need {
        Need {
            id: "n".into(),
            tool: tool.into(),
            input,
        }
    }

    #[test]
    fn answers_are_what_was_picked_and_written() {
        let q = questions(&need(
            "AskUserQuestion",
            json!({"questions":[
                {"question":"One?","options":[{"label":"A"},{"label":"B"}]},
                {"question":"Many?","multiSelect":true,"options":[{"label":"C"},{"label":"D"}]}]}),
        ));
        assert_eq!(answer(&q), None);
        pick(&q, 0, 0);
        pick(&q, 0, 1);
        assert_eq!(answer(&q), None, "the second has no answer yet");
        pick(&q, 1, 0);
        pick(&q, 1, 1);
        write(&q, 1, " E ");
        let is = |one: &str, many: &str| {
            let all = [("One?".into(), one.into()), ("Many?".into(), many.into())];
            Some(Answer::Choose(all.into()))
        };
        assert_eq!(answer(&q), is("B", "C, D, E"));
        // Where one answer is wanted, the last one counts.
        write(&q, 0, "neither");
        assert_eq!(answer(&q), is("neither", "C, D, E"));
        pick(&q, 0, 0);
        pick(&q, 1, 0);
        assert_eq!(answer(&q), is("A", "D, E"));
        pick(&q, 0, 0);
        assert_eq!(answer(&q), None);
    }

    #[test]
    fn all_of_a_change_is_shown() {
        let new: String = (0..5000).map(|n| format!("line {n}\n")).collect();
        let edit = json!({"file_path":"C:\\a\\b.rs","old_string":"- x","new_string":new,"replace_all":true});
        let edit = need("Edit", edit);
        let lines = lines(&edit);
        assert_eq!(lines.len(), 5001);
        assert_eq!((lines[0].sign, lines[0].text.as_str()), (-1, "-- x"));
        assert_eq!(lines[5000].sign, 1);
        assert_eq!(about(&edit), "C:\\a\\b.rs\nEvery place in the file.");
        // A command that begins with a sign isn't a change.
        let command = need("Bash", json!({"command":"-x\n+y"}));
        assert!(self::lines(&command).iter().all(|l| l.sign == 0));
    }
}
