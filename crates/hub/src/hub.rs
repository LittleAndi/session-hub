//! The hub itself: one thread that owns every session and handles one message at a time.
//!
//! Requests from windows, lines from Claude Code and the ends of processes all arrive in the same queue, so nothing
//! is shared and nothing polls. Whatever takes time, such as waiting for a process to end, happens on other threads.
use crate::launch::Launch;
use crate::log::Log;
use crate::process::{Output, Process};
use crate::roles::{MARK, instructions};
use crate::store::{KINDS, Record, Report, Store, VERSION};
use crate::tools::{Call, Desk, Tools, settings};
use hub_core::claude::{claude_path, messages_given, projects_dir, transcript_in};
use hub_core::conversation::{Item, Kind, items_of};
use hub_core::session::{Mode, Need, Role, Session, Setup, State, Update};
pub use hub_core::wire::NewSession;
use hub_core::wire::{Answer as Chosen, Outcome, Request};
use serde_json::{Value, json};
use std::fs::File;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// How long a session gets to end by itself. Claude Code saves its transcript meanwhile.
const TIME_TO_END: Duration = Duration::from_secs(8);

/// A process holds about 250 MB on Windows, and starting it again takes a few seconds.
pub const IDLE: Duration = Duration::from_secs(10 * 60);

/// After this many tries a turn that never finishes is left to the person.
const TRIES: u32 = 3;

pub struct Config {
    /// The hub's own files.
    pub data: PathBuf,
    /// Another program than the `claude` on PATH, for tests.
    pub claude: Option<PathBuf>,
    /// Another folder than `~/.claude`, for tests.
    pub claude_config: Option<PathBuf>,
    /// How long a session may do nothing before its process is ended to free the memory.
    pub idle: Duration,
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

const CUT_OFF: &str = "[hub] The hub was restarted in the middle of your turn. A tool call, permission request or \
question that was open then was cut off. That was not an answer or a refusal from the person. Check what was \
already done, then continue the same work from there, and ask again for what you still need. If the work was in \
fact finished, just say so.";

/// What went wrong, in words for the person.
type Answer<T> = Result<T, String>;

enum Message {
    Ask(Request, Sender<Outcome>),
    Subscribe(Window),
    /// Whose token is this?
    Role(String, Sender<Option<Role>>),
    /// From the session with this token.
    Tool(String, Call, Sender<Answer<String>>),
    /// From the process with this number.
    Output(String, u64, Output),
}

/// Takes updates until it says no.
type Window = Box<dyn FnMut(&Update) -> bool + Send>;

/// Passes the sessions' tool calls to the hub's thread.
#[derive(Clone)]
struct ToolDesk(Sender<Message>);

impl Desk for ToolDesk {
    fn role_of(&self, token: &str) -> Option<Role> {
        let (tx, rx) = channel();
        let _ = self.0.send(Message::Role(token.into(), tx));
        rx.recv().ok().flatten()
    }

    fn call(&self, token: &str, call: Call) -> Answer<String> {
        let (tx, rx) = channel();
        let _ = self.0.send(Message::Tool(token.into(), call, tx));
        rx.recv().unwrap_or(Err("The hub has stopped.".into()))
    }
}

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
        let tools = Tools::listen().map_err(StartError::Io)?;
        tools.serve(&ToolDesk(queue.clone()));
        let mut inner = Inner {
            log: Log::open(&config.data),
            store: Store::new(&config.data),
            config,
            queue: queue.clone(),
            sessions: vec![],
            windows: vec![],
            processes: 0,
            quitting: false,
            tools,
            lock,
        };
        inner.log.note("hub started");
        inner.load();
        let thread = std::thread::spawn(move || {
            inner.go_on();
            inner.run(&messages);
        });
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
    tools: Tools,
    lock: File,
}

struct Run {
    record: Record,
    /// Says who is calling when the session uses the hub's tools. A new one each time the hub starts.
    token: String,
    items: Vec<Item>,
    /// What Claude is writing. It becomes an item when it is whole.
    live: String,
    process: Option<Process>,
    /// Since when the process has had nothing to do.
    quiet_since: Instant,
    /// Commands and the like that run on in the process between turns.
    background: usize,
    /// It has set itself a timer, which only lives in the process.
    timer: bool,
    /// Settings that Claude Code hasn't agreed to yet: the request's id, and what to go back to if it refuses.
    unsettled: Vec<(String, Setup)>,
    /// The number of the last process.
    number: u64,
    /// Messages for the next process, while the last one is ending. Two must never write one conversation.
    waiting: Vec<String>,
}

impl Inner {
    fn run(&mut self, messages: &Receiver<Message>) {
        loop {
            let message = match self.next_sleep() {
                None => messages.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(at) => messages.recv_timeout(at.saturating_duration_since(Instant::now())),
            };
            match message {
                Ok(m) => self.handle(m),
                Err(RecvTimeoutError::Timeout) => self.put_to_sleep(),
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if self.quitting && self.sessions.iter().all(|r| r.process.is_none()) {
                break;
            }
        }
        self.log.note("hub ended");
        // Closing the file isn't enough where a process that is just being started has a copy of it.
        let _ = self.lock.unlock();
    }

    /// When the next idle session is due to have its process ended.
    fn next_sleep(&self) -> Option<Instant> {
        let since = self.sessions.iter().filter_map(Run::idle_since);
        since.min().map(|s| s + self.config.idle)
    }

    /// The conversation goes on in a new process at the next message.
    fn put_to_sleep(&mut self) {
        for at in 0..self.sessions.len() {
            let since = self.sessions[at].idle_since();
            if since.is_some_and(|s| s.elapsed() >= self.config.idle) {
                self.note(at, "has been idle, so its process ends");
                if let Some(p) = &mut self.sessions[at].process {
                    p.stop(TIME_TO_END);
                }
            }
        }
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
            Message::Role(token, reply) => {
                let at = self.with_token(&token);
                let _ = reply.send(at.map(|at| self.sessions[at].record.session.role));
            }
            Message::Tool(token, call, reply) => {
                let me = self
                    .with_token(&token)
                    .ok_or("There is no such session.".into());
                let _ = reply.send(me.and_then(|me| self.tool(me, &call)));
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
                self.send(at, Kind::User, &text)?;
                self.pass_on_reports(at);
            }
            Request::Answer {
                session,
                need,
                answer,
            } => {
                let at = self.find(&session)?;
                self.answer(at, &need, &answer)?;
            }
            Request::Configure {
                session,
                setup,
                for_sessions,
            } => {
                let at = self.find(&session)?;
                self.configure(at, setup, for_sessions)?;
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

    /// Go on with the turns that the last hub's end cut off, so that nobody has to notice and ask.
    fn go_on(&mut self) {
        for at in 0..self.sessions.len() {
            if !self.sessions[at].record.in_turn {
                continue;
            }
            if self.sessions[at].record.session.state == State::Terminal {
                continue;
            }
            if self.sessions[at].record.resumed >= TRIES {
                self.note(at, "was cut off too many times in a row");
                self.sessions[at].record.in_turn = false;
                self.save(at);
                let why = format!(
                    "The hub has ended {TRIES} times in the middle of this turn, so it isn't tried again by itself. \
                     Write something to go on."
                );
                self.add(
                    at,
                    vec![Item::new(Kind::Error, "The work was cut off", why)],
                );
                continue;
            }
            self.note(at, "goes on with a turn that was cut off");
            self.sessions[at].record.resumed += 1;
            self.save(at);
            if let Err(e) = self.resume(at) {
                self.add(
                    at,
                    vec![Item::new(Kind::Error, "The work could not go on", e)],
                );
            }
        }
    }

    fn resume(&mut self, at: usize) -> Answer<()> {
        let id = &self.sessions[at].record.session.id;
        let transcript = transcript_in(&self.projects(), id);
        let given = transcript.map(|t| messages_given(&t).unwrap_or_default());
        self.launch(at)?;
        let mut unseen = self.sessions[at].record.unanswered.clone();
        if let Some(mut given) = given {
            unseen.retain(|text| {
                // A command is written down in another form, and must not run twice.
                if text.starts_with('/') {
                    return false;
                }
                let found = given.iter().rposition(|g| g == text);
                found.map(|i| given.swap_remove(i)).is_none()
            });
            self.send(at, Kind::Report, CUT_OFF)?;
        }
        // They are in the conversation already.
        unseen.iter().for_each(|t| self.sessions[at].say(t));
        self.set_state(at, State::Working);
        Ok(())
    }

    fn projects(&self) -> PathBuf {
        let config = self.config.claude_config.as_ref();
        config.map_or_else(projects_dir, |c| c.join("projects"))
    }

    fn set_state(&mut self, at: usize, state: State) {
        self.sessions[at].quiet_since = Instant::now();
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
        check_setups(&new.setup, new.for_sessions.as_ref())?;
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
                folder: new.folder,
                setup: new.setup,
                for_sessions: new.for_sessions,
                actual: None,
                state: State::Stopped,
                needs: vec![],
            },
            brief: new.brief,
            reports: vec![],
            in_turn: false,
            unanswered: vec![],
            resumed: 0,
        };
        let saved = self.store.save(&record);
        saved.map_err(|e| format!("The session could not be saved: {e}"))?;
        let run = Run::new(record, vec![]);
        self.tell(&run.whole());
        self.sessions.push(run);
        self.note(self.sessions.len() - 1, "created");
        Ok(id)
    }

    /// From the person, or passed on by the hub when `kind` is a report.
    fn send(&mut self, at: usize, kind: Kind, text: &str) -> Answer<()> {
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
        let record = &mut self.sessions[at].record;
        record.in_turn = true;
        if text != CUT_OFF {
            record.unanswered.push(text.into());
        }
        self.save(at);
        self.add(at, vec![Item::new(kind, "", text)]);
        if self.sessions[at].record.session.needs.is_empty() {
            self.set_state(at, State::Working);
        }
        Ok(())
    }

    fn configure(&mut self, at: usize, setup: Setup, for_sessions: Option<Setup>) -> Answer<()> {
        check_setups(&setup, for_sessions.as_ref())?;
        let r = &mut self.sessions[at];
        r.record.session.for_sessions = for_sessions;
        let before = std::mem::replace(&mut r.record.session.setup, setup.clone());
        let mut asked = vec![];
        if setup.model != before.model {
            asked.push(json!({"subtype":"set_model","model":setup.model}));
        }
        if setup.mode != before.mode {
            asked.push(json!({"subtype":"set_permission_mode","mode":setup.mode.word()}));
        }
        // Without a process there is nobody to ask, and the next one starts with it.
        for request in asked.into_iter().filter(|_| r.process.is_some()) {
            let id = Uuid::new_v4().to_string();
            r.write(&json!({"type":"control_request","request_id":id,"request":request}));
            r.unsettled.push((id, before.clone()));
        }
        self.changed(at);
        Ok(())
    }

    fn setting_answered(&mut self, at: usize, response: &Value) {
        let r = &mut self.sessions[at];
        let place = r
            .unsettled
            .iter()
            .position(|(id, _)| response["request_id"] == id.as_str());
        let Some(place) = place else { return };
        let (_, before) = r.unsettled.remove(place);
        if response["subtype"] != "error" {
            return;
        }
        // Otherwise the next process would start with what this one refused.
        r.record.session.setup = before;
        self.changed(at);
        let why = response["error"]
            .as_str()
            .unwrap_or("Claude Code didn't say why.");
        self.add(
            at,
            vec![Item::new(Kind::Error, "The setting was not changed", why)],
        );
    }

    /// Claude Code says what it runs with, which can be another thing than what was asked for.
    fn runs_with(&mut self, at: usize, v: &Value) {
        let session = &mut self.sessions[at].record.session;
        let mut actual = session.actual.clone().unwrap_or_default();
        if let Some(model) = v["model"].as_str() {
            actual.model = model.into();
        }
        if let Some(mode) = v["permissionMode"].as_str() {
            let manual = mode == "default";
            actual.mode = if manual { Mode::Manual.word() } else { mode }.into();
        }
        if session.actual.as_ref() != Some(&actual) {
            session.actual = Some(actual);
            self.changed(at);
        }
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
        if !self.quitting {
            // The person wants it to end. When the hub ends, the next one goes on.
            r.record.in_turn = false;
            r.record.unanswered.clear();
            self.save(at);
        }
        let r = &mut self.sessions[at];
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
        if r.record.session.state == State::Terminal {
            return Err("The session is open in a terminal.".into());
        }
        if !r.record.session.folder.is_dir() {
            return Err(format!(
                "The folder {} is gone.",
                r.record.session.folder.display()
            ));
        }
        let claude = self.config.claude.clone().or_else(claude_path);
        let claude = claude.ok_or("Claude Code was not found on PATH.")?;
        let id = r.record.session.id.clone();
        let settings = settings(self.tools.port, &r.token);
        let own = self.store.folder_of(&id);
        let (role_file, mcp_file) = (own.join("role.txt"), own.join("mcp.json"));
        std::fs::write(&role_file, instructions(r.record.session.role))
            .and_then(|()| std::fs::write(&mcp_file, settings.to_string()))
            .map_err(|e| format!("The session's files could not be written: {e}"))?;

        let config = self.config.claude_config.as_ref();
        let resume = transcript_in(&self.projects(), &id).is_some();
        let mut command = Launch {
            claude: &claude,
            session: id.parse().expect("made from a Uuid"),
            resume,
            name: &r.record.session.name,
            folder: &r.record.session.folder,
            model: &r.record.session.setup.model,
            permission_mode: r.record.session.setup.mode.word(),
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
        (r.background, r.timer) = (0, false);
        r.unsettled.clear();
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
            self.sessions[at].record.in_turn = false;
            self.sessions[at].record.unanswered.clear();
            self.save(at);
            self.add(at, vec![Item::new(Kind::Error, "Claude stopped", why)]);
            self.tell_parent(at, "stopped unexpectedly");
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
            "system" if v["subtype"] == "init" => {
                self.check_tools(at, v);
                self.runs_with(at, v);
                self.sessions[at].record.in_turn = true;
                self.set_state(at, State::Working);
            }
            "system" if v["permissionMode"].is_string() => self.runs_with(at, v),
            "control_response" => self.setting_answered(at, &v["response"]),
            "system" if v["subtype"] == "background_tasks_changed" => {
                let r = &mut self.sessions[at];
                r.background = v["tasks"].as_array().map_or(0, Vec::len);
                r.quiet_since = Instant::now();
            }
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
            "assistant" | "user" => {
                let blocks = v["message"]["content"].as_array().into_iter().flatten();
                for b in blocks.filter(|b| b["type"] == "tool_use") {
                    match b["name"].as_str() {
                        Some("ScheduleWakeup") => {
                            self.sessions[at].timer = b["input"]["stop"] != true
                        }
                        Some("CronCreate") => self.sessions[at].timer = true,
                        _ => {}
                    }
                }
                self.add(at, items_of(v));
            }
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

    /// Without the hub's tools a session works on alone, and nobody would know why.
    fn check_tools(&mut self, at: usize, init: &Value) {
        let mut servers = init["mcp_servers"].as_array().into_iter().flatten();
        let connected = servers.any(|s| s["name"] == "hub" && s["status"] == "connected");
        let title = "The hub's tools are missing";
        // Every turn begins with this line, so it is only said once in a row.
        let told = |i: &Item| i.kind == Kind::Error && i.title == title;
        if !connected && !self.sessions[at].items.iter().any(told) {
            self.note(at, "did not connect to the hub's tools");
            let why = "Claude Code did not connect to them, so this session can't start others or report.";
            self.add(at, vec![Item::new(Kind::Error, title, why)]);
        }
    }

    fn with_token(&self, token: &str) -> Option<usize> {
        self.sessions.iter().position(|r| r.token == token)
    }

    /// A session of this orchestrator's own, by name.
    fn child(&self, me: usize, name: &str) -> Answer<usize> {
        let mine = |r: &Run| {
            let s = &r.record.session;
            s.name == name && s.parent.as_ref() == Some(&self.sessions[me].record.session.id)
        };
        let at = self.sessions.iter().position(mine);
        at.ok_or(format!("You have no session named {name}."))
    }

    /// Session `me` uses one of the hub's tools.
    fn tool(&mut self, me: usize, call: &Call) -> Answer<String> {
        let arg = |k: &str| call.input[k].as_str().unwrap_or("").trim();
        let Session { name, role, .. } = self.sessions[me].record.session.clone();
        match (role, call.tool.as_str()) {
            (Role::Orchestrator, "start_session") => {
                let role = match arg("role") {
                    "delivery" => Role::Delivery,
                    "exploration" => Role::Exploration,
                    _ => return Err("The role is delivery or exploration.".into()),
                };
                self.start_child(me, role, &call.input)
            }
            (Role::Orchestrator, "list_sessions") => Ok(self.list_children(me)),
            (Role::Orchestrator, "read_session") => {
                let at = self.child(me, arg("name"))?;
                Ok(self.sessions[at].last_part())
            }
            (Role::Orchestrator, "message_session") => {
                let at = self.child(me, arg("name"))?;
                if arg("text").is_empty() {
                    return Err("There is nothing to send.".into());
                }
                let text = format!(
                    "{MARK} Message from the orchestrator {name}:\n\n{}",
                    arg("text")
                );
                self.send(at, Kind::Report, &text)?;
                Ok("Sent.".into())
            }
            (Role::Delivery | Role::Exploration, "report") => {
                self.report(me, arg("kind"), arg("summary"), arg("details"))
            }
            _ => Err(format!("You have no tool named {}.", call.tool)),
        }
    }

    fn start_child(&mut self, me: usize, role: Role, input: &Value) -> Answer<String> {
        let arg = |k: &str| input[k].as_str().unwrap_or("").trim();
        let (name, brief, folder) = (arg("name"), arg("brief"), arg("folder"));
        let fits = |c: char| c.is_alphanumeric() || "-_.".contains(c);
        if !name.starts_with(char::is_alphanumeric)
            || name.chars().count() > 40
            || !name.chars().all(fits)
        {
            return Err("Give a name of at most 40 letters, digits and hyphens that starts with a letter or digit.".into());
        }
        if brief.is_empty() {
            return Err("Give a brief. The session knows nothing else.".into());
        }
        if self.child(me, name).is_ok() {
            return Err(format!(
                "You already have a session named {name}. Write to it with message_session."
            ));
        }
        let mine = self.sessions[me].record.session.clone();
        let folder = match folder {
            "" => mine.folder,
            f if PathBuf::from(f).is_absolute() => f.into(),
            _ => return Err("Give the folder's full path.".into()),
        };
        let mut setup = mine.for_sessions.unwrap_or(mine.setup);
        if !arg("model").is_empty() {
            setup.model = arg("model").into();
        }
        if !arg("permission_mode").is_empty() {
            let mode: Mode = serde_json::from_value(input["permission_mode"].clone())
                .map_err(|_| "The permission mode is plan, manual, acceptEdits or auto.")?;
            if mode > setup.mode {
                let most = setup.mode.word();
                return Err(format!(
                    "The person allows your sessions at most the mode {most}."
                ));
            }
            setup.mode = mode;
        }
        let id = self.create(NewSession {
            name: name.into(),
            role,
            parent: Some(mine.id),
            folder,
            setup,
            for_sessions: None,
            brief: brief.into(),
        })?;
        let at = self.find(&id)?;
        let text = format!(
            "{MARK} Brief from the orchestrator {}:\n\n{brief}",
            mine.name
        );
        self.send(at, Kind::Report, &text)?;
        Ok(format!(
            "Started {name}. Its reports will arrive as messages, so end your turn instead of waiting."
        ))
    }

    fn list_children(&self, me: usize) -> String {
        let id = &self.sessions[me].record.session.id;
        let mine = self.sessions.iter().map(|r| &r.record);
        let mine = mine.filter(|r| r.session.parent.as_ref() == Some(id));
        let list: Vec<Value> = mine
            .map(|r| {
                let last = r
                    .reports
                    .last()
                    .map(|l| format!("{}: {}", l.kind, l.summary));
                json!({"name":r.session.name,"role":r.session.role,"state":r.session.state,
                    "folder":r.session.folder,"last_report":last})
            })
            .collect();
        serde_json::to_string_pretty(&list).unwrap_or_default()
    }

    fn report(&mut self, me: usize, kind: &str, summary: &str, details: &str) -> Answer<String> {
        if !KINDS.contains(&kind) {
            return Err(format!("The kind is one of {}.", KINDS.join(", ")));
        }
        if summary.is_empty() {
            return Err("Give a summary of one sentence.".into());
        }
        let since_1970 = SystemTime::now().duration_since(UNIX_EPOCH);
        self.sessions[me].record.reports.push(Report {
            kind: kind.into(),
            // It becomes part of a heading.
            summary: summary.split_whitespace().collect::<Vec<_>>().join(" "),
            details: details.into(),
            at: since_1970.map_or(0, |d| d.as_secs()),
            delivered: false,
        });
        // Kept before it is sent, so that it isn't lost if that fails.
        self.save(me);
        self.note(me, &format!("reported {kind}"));
        let parent = self.sessions[me].record.session.parent.clone();
        let parent = self.find(&parent.unwrap_or_default())?;
        self.pass_on_reports(parent);
        let arrived = self.sessions[me].record.reports.iter().all(|r| r.delivered);
        Ok(if arrived {
            "The orchestrator has it.".into()
        } else {
            "It is kept, and the orchestrator gets it as soon as it can be reached.".into()
        })
    }

    /// Give an orchestrator the reports that it hasn't been sent.
    fn pass_on_reports(&mut self, to: usize) {
        let id = self.sessions[to].record.session.id.clone();
        for at in 0..self.sessions.len() {
            if self.sessions[at].record.session.parent.as_ref() != Some(&id) {
                continue;
            }
            for i in 0..self.sessions[at].record.reports.len() {
                let record = &self.sessions[at].record;
                let (name, r) = (&record.session.name, &record.reports[i]);
                if r.delivered {
                    continue;
                }
                let text = format!(
                    "{MARK} Automated report from session {name}: {}: {}\n\n{}",
                    r.kind, r.summary, r.details
                );
                if let Err(e) = self.send(to, Kind::Report, text.trim_end()) {
                    return self.note(to, &format!("did not get a report: {e}"));
                }
                self.sessions[at].record.reports[i].delivered = true;
                self.save(at);
            }
        }
    }

    fn turn_ended(&mut self, at: usize, v: &Value) {
        let how = v["terminal_reason"].as_str().or(v["subtype"].as_str());
        self.note(at, &format!("turn ended, {}", how.unwrap_or("unknown")));
        let aborted = how.is_some_and(|h| h.starts_with("aborted"));
        // Messages that came during the turn and get one of their own.
        let queued = v["queued_turn_count"].as_u64().unwrap_or(0) as usize;
        if !self.quitting {
            let record = &mut self.sessions[at].record;
            let answered = record.unanswered.len().saturating_sub(queued);
            record.unanswered.drain(..answered);
            record.in_turn = queued > 0;
            if v["is_error"] != true {
                record.resumed = 0;
            }
            self.save(at);
        }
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
        if v["is_error"] == true && !aborted {
            self.tell_parent(at, "had an error and has stopped working");
        }
    }

    /// An orchestrator waits for reports, and a session that failed sends none.
    fn tell_parent(&mut self, at: usize, what: &str) {
        let s = &self.sessions[at].record.session;
        let Some(parent) = s.parent.as_ref().and_then(|p| self.find(p).ok()) else {
            return;
        };
        let text = format!(
            "{MARK} Session {} {what}. It won't go on by itself. Write to it with message_session to have it go on, \
             or tell the person if it keeps failing.",
            s.name
        );
        if let Err(e) = self.send(parent, Kind::Report, &text) {
            self.note(parent, &format!("did not hear of a failure: {e}"));
        }
    }
}

impl Run {
    fn new(record: Record, items: Vec<Item>) -> Self {
        Run {
            record,
            token: Uuid::new_v4().to_string(),
            items,
            live: String::new(),
            process: None,
            quiet_since: Instant::now(),
            background: 0,
            timer: false,
            unsettled: vec![],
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

    /// Since when nothing would be lost if its process ended. `None` when something would, or there is none.
    fn idle_since(&self) -> Option<Instant> {
        let running = self.process.as_ref().is_some_and(|p| !p.is_stopping());
        let idle = self.record.session.state == State::Idle && self.background == 0 && !self.timer;
        (running && idle).then_some(self.quiet_since)
    }

    /// The end of the conversation, for its orchestrator.
    fn last_part(&self) -> String {
        const ITEMS: usize = 20;
        const LETTERS: usize = 1500;
        let mut s = format!("It is {:?}.\n", self.record.session.state).to_lowercase();
        for i in &self.items[self.items.len().saturating_sub(ITEMS)..] {
            let cut = i.text.char_indices().nth(LETTERS);
            let text = cut.map_or(i.text.as_str(), |(at, _)| &i.text[..at]);
            let more = if cut.is_some() { " …" } else { "" };
            s += &format!("\n{:?} {}\n{text}{more}\n", i.kind, i.title);
        }
        s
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

fn check_setups(own: &Setup, for_sessions: Option<&Setup>) -> Answer<()> {
    // The model goes on a command line.
    let fits = |c: char| c.is_ascii_alphanumeric() || "-_.:@/[]".contains(c);
    let good = |m: &str| (1..100).contains(&m.len()) && !m.starts_with('-') && m.chars().all(fits);
    let mut models = [Some(own), for_sessions]
        .into_iter()
        .flatten()
        .map(|s| &s.model);
    match models.find(|m| !good(m)) {
        Some(m) => Err(format!("{m:?} is not the name of a model.")),
        None => Ok(()),
    }
}
