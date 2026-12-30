//! The hub itself: one thread that owns every session and handles one message at a time.
//!
//! Requests from windows, lines from Claude Code and the ends of processes all arrive in the same queue, so nothing
//! is shared and nothing polls. Whatever takes time, such as waiting for a process to end, happens on other threads.
use crate::launch::Launch;
use crate::log::Log;
use crate::process::{Output, Process};
use crate::store::{Record, Store, VERSION};
use hub_core::claude::{claude_path, projects_dir, transcript_in};
use hub_core::conversation::{Item, Kind, items_of};
use hub_core::session::{Need, Role, Session, State, Update};
pub use hub_core::wire::NewSession;
use hub_core::wire::{Answer as Chosen, Outcome, Request};
use serde_json::{Value, json};
use std::fs::File;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// How long a session gets to end by itself. Claude Code saves its transcript meanwhile.
const TIME_TO_END: Duration = Duration::from_secs(8);

pub struct Config {
    /// The hub's own files.
    pub data: PathBuf,
    /// Another program than the `claude` on PATH, for tests.
    pub claude: Option<PathBuf>,
    /// Another folder than `~/.claude`, for tests.
    pub claude_config: Option<PathBuf>,
}

#[derive(Debug)]
pub enum StartError {
    /// Two hubs would write the same conversations.
    AlreadyRunning,
    Io(std::io::Error),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            StartError::AlreadyRunning => write!(f, "A hub is running already."),
            StartError::Io(e) => write!(f, "The hub could not open its folder: {e}"),
        }
    }
}

impl std::error::Error for StartError {}

/// What went wrong, in words for the person.
type Answer<T> = Result<T, String>;

enum Message {
    Ask(Request, Sender<Outcome>),
    Subscribe(Window),
    /// From the process with this number.
    Output(String, u64, Output),
}

/// Takes updates until it says no.
type Window = Box<dyn FnMut(&Update) -> bool + Send>;

/// A running hub.
pub struct Hub {
    queue: Sender<Message>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Hub {
    pub fn start(config: Config) -> Result<Self, StartError> {
        std::fs::create_dir_all(&config.data).map_err(StartError::Io)?;
        let lock = File::create(config.data.join("hub.lock")).map_err(StartError::Io)?;
        lock.try_lock().map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => StartError::AlreadyRunning,
            std::fs::TryLockError::Error(e) => StartError::Io(e),
        })?;
        let (queue, messages) = channel();
        let mut inner = Inner {
            log: Log::open(&config.data),
            store: Store::new(&config.data),
            config,
            queue: queue.clone(),
            sessions: vec![],
            windows: vec![],
            processes: 0,
            quitting: false,
            lock,
        };
        inner.log.note("hub started");
        inner.load();
        let thread = std::thread::spawn(move || inner.run(&messages));
        Ok(Hub {
            queue,
            thread: Mutex::new(Some(thread)),
        })
    }

    /// Wait for what comes of a request. For `Quit` that is when the hub begins to end.
    pub fn ask(&self, request: Request) -> Outcome {
        let (tx, rx) = channel();
        let _ = self.queue.send(Message::Ask(request, tx));
        rx.recv().unwrap_or(Err("The hub has stopped.".into()))
    }

    /// Everything there is, and then every change, until `window` gives false.
    pub fn subscribe(&self, window: impl FnMut(&Update) -> bool + Send + 'static) {
        let _ = self.queue.send(Message::Subscribe(Box::new(window)));
    }

    /// Returns when the hub has ended.
    pub fn wait(&self) {
        let thread = self.thread.lock().unwrap().take();
        if let Some(t) = thread {
            let _ = t.join();
        }
    }
}

struct Inner {
    log: Log,
    store: Store,
    config: Config,
    queue: Sender<Message>,
    sessions: Vec<Run>,
    windows: Vec<Window>,
    /// How many processes have been started, to tell them apart.
    processes: u64,
    quitting: bool,
    lock: File,
}

struct Run {
    record: Record,
    items: Vec<Item>,
    /// What Claude is writing. It becomes an item when it is whole.
    live: String,
    process: Option<Process>,
    /// The number of the last process.
    number: u64,
    /// Messages for the next process, while the last one is ending. Two must never write one conversation.
    waiting: Vec<String>,
}

impl Inner {
    fn run(&mut self, messages: &Receiver<Message>) {
        while let Ok(m) = messages.recv() {
            self.handle(m);
            if self.quitting && self.sessions.iter().all(|r| r.process.is_none()) {
                break;
            }
        }
        self.log.note("hub ended");
        // Closing the file isn't enough where a process that is just being started has a copy of it.
        let _ = self.lock.unlock();
    }

    fn handle(&mut self, message: Message) {
        match message {
            Message::Ask(request, reply) => {
                let outcome = self.ask(request);
                // Nobody may be waiting for it any more, which is fine.
                let _ = reply.send(outcome);
            }
            Message::Subscribe(mut window) => {
                if self.sessions.iter().all(|r| window(&r.whole())) {
                    self.windows.push(window);
                }
            }
            Message::Output(id, number, output) => {
                if let Ok(at) = self.find(&id)
                    && self.sessions[at].number == number
                {
                    match output {
                        Output::Line(v) => self.line(at, &v),
                        Output::Ended { why } => self.ended(at, &why),
                    }
                }
            }
        }
    }

    fn ask(&mut self, request: Request) -> Outcome {
        match request {
            Request::Create(new) => return self.create(new).map(Some),
            Request::Send { session, text } => {
                let at = self.find(&session)?;
                self.send(at, &text)?;
            }
            Request::Answer {
                session,
                need,
                answer,
            } => {
                let at = self.find(&session)?;
                self.answer(at, &need, &answer)?;
            }
            Request::Interrupt { session } => {
                let at = self.find(&session)?;
                self.interrupt(at);
            }
            Request::Stop { session } => {
                let at = self.find(&session)?;
                self.stop(at);
            }
            Request::Ping => {}
            Request::Quit => {
                self.log.note("hub is ending");
                self.quitting = true;
                (0..self.sessions.len()).for_each(|at| self.stop(at));
            }
        }
        Ok(None)
    }

    fn find(&self, id: &str) -> Answer<usize> {
        let at = self.sessions.iter().position(|r| r.record.session.id == id);
        at.ok_or("There is no such session.".into())
    }

    fn tell(&mut self, update: &Update) {
        self.windows.retain_mut(|w| w(update));
    }

    /// Something other than the conversation changed.
    fn changed(&mut self, at: usize) {
        self.save(at);
        let session = self.sessions[at].record.session.clone();
        self.tell(&Update::Changed { session });
    }

    fn save(&mut self, at: usize) {
        if let Err(e) = self.store.save(&self.sessions[at].record) {
            self.note(at, &format!("could not be saved: {e}"));
        }
    }

    /// Take over what the last hub left.
    fn load(&mut self) {
        let (found, problems) = self.store.load();
        for p in problems {
            self.log.note(&p);
        }
        for (mut record, items) in found {
            record.session.needs.clear();
            if record.session.state != State::Terminal {
                record.session.state = State::Stopped;
            }
            self.sessions.push(Run::new(record, items));
        }
        let n = self.sessions.len();
        self.log.note(&format!("sessions found: {n}"));
    }

    fn set_state(&mut self, at: usize, state: State) {
        if self.sessions[at].record.session.state != state {
            self.sessions[at].record.session.state = state;
            self.changed(at);
        }
    }

    fn add(&mut self, at: usize, items: Vec<Item>) {
        if items.is_empty() {
            return;
        }
        let r = &mut self.sessions[at];
        r.items.extend(items.iter().cloned());
        r.live.clear();
        let id = r.record.session.id.clone();
        if let Err(e) = self.store.append(&id, &items) {
            self.note(at, &format!("conversation could not be saved: {e}"));
        }
        self.tell(&Update::Items { id, items });
    }

    /// A line about a session in the log. The name is the person's own words, so the id has to do.
    fn note(&mut self, at: usize, what: &str) {
        let s = &self.sessions[at].record.session;
        let what = format!("{:?} {}: {what}", s.role, &s.id[..8]).to_lowercase();
        self.log.note(&what);
    }

    fn create(&mut self, new: NewSession) -> Answer<String> {
        let name = new.name.trim();
        if name.is_empty() || name.chars().count() > 60 || name.contains(char::is_control) {
            return Err("Give the session a name of at most 60 characters.".into());
        }
        if !new.folder.is_dir() {
            return Err(format!("There is no folder {}.", new.folder.display()));
        }
        if let Some(p) = &new.parent {
            self.find(p)?;
        }
        let id = Uuid::new_v4().to_string();
        let since_1970 = SystemTime::now().duration_since(UNIX_EPOCH);
        let record = Record {
            version: VERSION,
            created: since_1970.map_or(0, |d| d.as_micros() as u64),
            session: Session {
                id: id.clone(),
                name: name.into(),
                role: new.role,
                parent: new.parent,
                state: State::Stopped,
                needs: vec![],
            },
            folder: new.folder,
            model: new.model,
            permission_mode: new.permission_mode,
            brief: new.brief,
            reports: vec![],
        };
        let saved = self.store.save(&record);
        saved.map_err(|e| format!("The session could not be saved: {e}"))?;
        let run = Run::new(record, vec![]);
        self.tell(&run.whole());
        self.sessions.push(run);
        self.note(self.sessions.len() - 1, "created");
        Ok(id)
    }

    fn send(&mut self, at: usize, text: &str) -> Answer<()> {
        if self.quitting {
            return Err("The hub is ending.".into());
        }
        if text.trim().is_empty() {
            return Err("There is nothing to send.".into());
        }
        let ending = self.sessions[at]
            .process
            .as_ref()
            .is_some_and(Process::is_stopping);
        if ending {
            self.sessions[at].waiting.push(text.into());
        } else {
            self.launch(at)?;
            self.sessions[at].say(text);
        }
        self.add(at, vec![Item::new(Kind::User, "", text)]);
        if self.sessions[at].record.session.needs.is_empty() {
            self.set_state(at, State::Working);
        }
        Ok(())
    }

    fn interrupt(&mut self, at: usize) {
        self.sessions[at].write(
            &json!({"type":"control_request","request_id":Uuid::new_v4().to_string(),
            "request":{"subtype":"interrupt"}}),
        );
    }

    fn stop(&mut self, at: usize) {
        let r = &mut self.sessions[at];
        // Said to a session that was still ending, so nobody waits for it.
        r.waiting.clear();
        if r.process.as_ref().is_none_or(Process::is_stopping) {
            return;
        }
        self.note(at, "asked to end");
        if self.sessions[at].record.session.state != State::Idle {
            // Left to finish, it would work on with nobody to ask.
            self.interrupt(at);
        }
        let process = self.sessions[at].process.as_mut();
        process.expect("checked above").stop(TIME_TO_END);
    }

    /// See to it that the session has a process.
    fn launch(&mut self, at: usize) -> Answer<()> {
        let r = &self.sessions[at];
        if r.process.is_some() {
            return Ok(());
        }
        if !r.record.folder.is_dir() {
            return Err(format!("The folder {} is gone.", r.record.folder.display()));
        }
        let claude = self.config.claude.clone().or_else(claude_path);
        let claude = claude.ok_or("Claude Code was not found on PATH.")?;
        let id = r.record.session.id.clone();
        let own = self.store.folder_of(&id);
        let (role_file, mcp_file) = (own.join("role.txt"), own.join("mcp.json"));
        std::fs::write(&role_file, role_text(r.record.session.role))
            .and_then(|()| std::fs::write(&mcp_file, r#"{"mcpServers":{}}"#))
            .map_err(|e| format!("The session's files could not be written: {e}"))?;

        let config = self.config.claude_config.as_ref();
        let projects = config.map_or_else(projects_dir, |c| c.join("projects"));
        let resume = transcript_in(&projects, &id).is_some();
        let mut command = Launch {
            claude: &claude,
            session: id.parse().expect("made from a Uuid"),
            resume,
            name: &r.record.session.name,
            folder: &r.record.folder,
            model: &r.record.model,
            permission_mode: &r.record.permission_mode,
            role_file: &role_file,
            mcp_file: &mcp_file,
        }
        .command();
        if let Some(c) = config {
            command.env("CLAUDE_CONFIG_DIR", c);
        }

        self.processes += 1;
        let (number, queue) = (self.processes, self.queue.clone());
        let process = Process::start(command, move |o| {
            let _ = queue.send(Message::Output(id.clone(), number, o));
        });
        let process = process.map_err(|e| {
            self.note(at, &format!("did not start: {e}"));
            format!("Claude Code did not start: {e}")
        })?;
        let how = if resume { "resumed" } else { "started" };
        self.note(at, &format!("{how} as process {}", process.pid));
        let r = &mut self.sessions[at];
        r.number = number;
        r.process = Some(process);
        r.write(&json!({"type":"control_request","request_id":"init","request":{"subtype":"initialize"}}));
        Ok(())
    }

    fn ended(&mut self, at: usize, why: &str) {
        let r = &mut self.sessions[at];
        let asked_to = r.process.take().is_some_and(|p| p.is_stopping());
        r.live.clear();
        r.record.session.needs.clear();
        r.record.session.state = State::Stopped;
        self.changed(at);
        // The rest of `why` is the error output, which may quote the conversation.
        let how = why.lines().next().unwrap_or("");
        if asked_to {
            self.note(at, &format!("ended, {how}"));
        } else {
            self.note(at, &format!("ended by itself, {how}"));
            self.add(at, vec![Item::new(Kind::Error, "Claude stopped", why)]);
        }

        let waiting = std::mem::take(&mut self.sessions[at].waiting);
        if waiting.is_empty() {
            return;
        }
        match self.launch(at) {
            Ok(()) => {
                waiting.iter().for_each(|t| self.sessions[at].say(t));
                self.set_state(at, State::Working);
            }
            Err(e) => self.add(
                at,
                vec![Item::new(Kind::Error, "The message was not sent", e)],
            ),
        }
    }

    /// One line from Claude Code.
    fn line(&mut self, at: usize, v: &Value) {
        match v["type"].as_str().unwrap_or("") {
            // Every turn begins with one, also a turn that Claude Code starts itself.
            "system" if v["subtype"] == "init" => self.set_state(at, State::Working),
            "stream_event" if v["parent_tool_use_id"].is_null() => {
                if let Some(more) = v["event"]["delta"]["text"].as_str() {
                    let r = &mut self.sessions[at];
                    r.live.push_str(more);
                    let id = r.record.session.id.clone();
                    self.tell(&Update::Live {
                        id,
                        more: more.into(),
                    });
                }
            }
            "assistant" | "user" => self.add(at, items_of(v)),
            "control_request" => self.request(at, v),
            "control_cancel_request" => {
                let needs = &mut self.sessions[at].record.session.needs;
                needs.retain(|n| v["request_id"] != n.id.as_str());
                if needs.is_empty() {
                    self.sessions[at].record.session.state = State::Working;
                }
                self.changed(at);
            }
            "result" => self.turn_ended(at, v),
            _ => {}
        }
    }

    /// Claude Code asks for something. The person answers a permission request or a question.
    fn request(&mut self, at: usize, v: &Value) {
        let (id, q) = (v["request_id"].as_str().unwrap_or(""), &v["request"]);
        let r = &mut self.sessions[at];
        if q["subtype"] != "can_use_tool" {
            r.write(&json!({"type":"control_response","response":
                {"subtype":"error","request_id":id,"error":"not supported by this host"}}));
            return;
        }
        r.record.session.needs.push(Need {
            id: id.into(),
            tool: q["tool_name"].as_str().unwrap_or("").into(),
            input: q["input"].clone(),
        });
        r.record.session.state = State::Waiting;
        self.changed(at);
    }

    fn answer(&mut self, at: usize, need: &str, answer: &Chosen) -> Answer<()> {
        let r = &mut self.sessions[at];
        let needs = &mut r.record.session.needs;
        let place = needs.iter().position(|n| n.id == need);
        let place = place.ok_or("This has been answered or withdrawn already.")?;
        let need = &needs[place];
        let fits = match answer {
            Chosen::Allow => !need.is_question(),
            Chosen::Choose(answers) => need.is_question() && !answers.is_empty(),
            Chosen::Refuse => true,
        };
        if !fits {
            return Err("The answer doesn't fit what was asked.".into());
        }
        let need = needs.remove(place);
        if needs.is_empty() {
            r.record.session.state = State::Working;
        }
        let mut input = need.input.clone();
        let (response, item) = match answer {
            Chosen::Allow => (
                json!({"behavior":"allow","updatedInput":input}),
                Item::new(Kind::Note, "", format!("You allowed {}", need.tool)),
            ),
            Chosen::Choose(answers) => {
                input["answers"] = json!(answers);
                let said: Vec<_> = answers.iter().map(|(q, a)| format!("{q}\n{a}")).collect();
                (
                    json!({"behavior":"allow","updatedInput":input}),
                    Item::new(Kind::User, "", said.join("\n\n")),
                )
            }
            Chosen::Refuse if need.is_question() => (
                json!({"behavior":"deny","message":"The person chose not to answer. Go on without it, or ask in another way."}),
                Item::new(Kind::Note, "", "You didn't answer the question"),
            ),
            Chosen::Refuse => (
                json!({"behavior":"deny","message":"The person refused this."}),
                Item::new(Kind::Note, "", format!("You refused {}", need.tool)),
            ),
        };
        r.write(&json!({"type":"control_response","response":
            {"subtype":"success","request_id":need.id,"response":response}}));
        self.changed(at);
        self.add(at, vec![item]);
        Ok(())
    }

    fn turn_ended(&mut self, at: usize, v: &Value) {
        let how = v["terminal_reason"].as_str().or(v["subtype"].as_str());
        self.note(at, &format!("turn ended, {}", how.unwrap_or("unknown")));
        let aborted = how.is_some_and(|h| h.starts_with("aborted"));
        let r = &self.sessions[at];
        // A refused request has said so in the conversation already.
        let told = r.items.last().is_some_and(|i| i.kind == Kind::Error);
        if v["is_error"] == true && !aborted && !told {
            let why = v["errors"][0].as_str().or(v["result"].as_str());
            let why = why.or(how).unwrap_or("Claude Code didn't say why.");
            self.add(at, vec![Item::new(Kind::Error, "The turn failed", why)]);
        }
        if self.sessions[at].record.session.needs.is_empty() {
            self.set_state(at, State::Idle);
        }
    }
}

impl Run {
    fn new(record: Record, items: Vec<Item>) -> Self {
        Run {
            record,
            items,
            live: String::new(),
            process: None,
            number: 0,
            waiting: vec![],
        }
    }

    fn whole(&self) -> Update {
        Update::Whole {
            session: self.record.session.clone(),
            items: self.items.clone(),
            live: self.live.clone(),
        }
    }

    fn write(&self, line: &Value) {
        if let Some(p) = &self.process {
            p.write(line);
        }
    }

    fn say(&self, text: &str) {
        self.write(&json!({"type":"user","message":{"role":"user","content":text}}));
    }
}

fn role_text(role: Role) -> &'static str {
    match role {
        Role::Orchestrator => {
            "You are an orchestrator in Session hub. The person talks to you in its window."
        }
        Role::Delivery => "You are a delivery session in Session hub, started by an orchestrator.",
        Role::Exploration => {
            "You are an exploration session in Session hub, started by an orchestrator. Change nothing."
        }
    }
}
