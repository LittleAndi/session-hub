//! The hub with sessions that are stand-ins for Claude Code.
mod common;

use common::{Folder, STAND_IN};
use hub::hub::{Config, Hub, NewSession, StartError};
use hub_core::conversation::{Item, Kind};
use hub_core::session::{Role, State, Update};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

fn hub_in(folder: &Folder) -> Hub {
    Hub::start(config(folder)).unwrap()
}

fn config(folder: &Folder) -> Config {
    Config {
        data: folder.0.join("data"),
        claude: Some(STAND_IN.into()),
        claude_config: Some(folder.0.join("claude")),
    }
}

fn session_in(folder: &Folder) -> NewSession {
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    NewSession {
        name: "Beställningar".into(),
        role: Role::Orchestrator,
        parent: None,
        folder: work,
        model: "sonnet".into(),
        permission_mode: "manual".into(),
        brief: String::new(),
    }
}

/// What a window that follows along has seen of one session.
struct Window {
    updates: Receiver<Update>,
    items: Vec<Item>,
    live: String,
    state: State,
    needs: usize,
}

impl Window {
    fn on(hub: &Hub) -> Self {
        Window {
            updates: hub.subscribe(),
            items: vec![],
            live: String::new(),
            state: State::Stopped,
            needs: 0,
        }
    }

    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        while !done(self) {
            let u = self.updates.recv_timeout(Duration::from_secs(20));
            match u.unwrap_or_else(|_| panic!("never {what}: {:?} {:#?}", self.state, self.items)) {
                Update::Whole {
                    session,
                    items,
                    live,
                } => {
                    (self.state, self.needs) = (session.state, session.needs.len());
                    (self.items, self.live) = (items, live);
                }
                Update::Changed { session } => {
                    (self.state, self.needs) = (session.state, session.needs.len());
                }
                Update::Items { items, .. } => {
                    self.items.extend(items);
                    self.live.clear();
                }
                Update::Live { more, .. } => self.live += &more,
            }
        }
    }

    /// Until it has said this, and the turn is over.
    fn until_said(&mut self, text: &str) {
        self.until(text, |w| {
            w.state == State::Idle && w.items.iter().any(|i| i.text == text)
        });
    }

    fn last(&self) -> &Item {
        self.items.last().unwrap()
    }
}

#[test]
fn a_session_answers_stops_and_goes_on() {
    let folder = Folder::new();
    let hub = hub_in(&folder);
    let mut window = Window::on(&hub);
    let id = hub.create(session_in(&folder)).unwrap();
    hub.send(&id, "hej åäö").unwrap();
    window.until_said("You said: hej åäö");
    assert_eq!(window.items[0], Item::new(Kind::User, "", "hej åäö"));

    hub.stop(&id).unwrap();
    // Sent while the old process may still be ending, which has to wait its turn.
    hub.send(&id, "count").unwrap();
    window.until_said("You have sent 2 messages.");
    assert!(
        window.items.iter().all(|i| i.kind != Kind::Error),
        "{:#?}",
        window.items
    );

    // A window that comes later sees the same.
    let mut late = Window::on(&hub);
    late.until("everything", |w| w.items == window.items);
    hub.quit();
}

#[test]
fn a_message_during_a_turn_gets_its_answer() {
    let folder = Folder::new();
    let hub = hub_in(&folder);
    let mut window = Window::on(&hub);
    let id = hub.create(session_in(&folder)).unwrap();
    hub.send(&id, "tool").unwrap();
    hub.send(&id, "more").unwrap();
    window.until_said("You said: more");
    assert!(window.items.iter().any(|i| i.text == "It says **Hello**."));
    hub.quit();
}

#[test]
fn a_death_shows_in_the_conversation() {
    let folder = Folder::new();
    let hub = hub_in(&folder);
    let mut window = Window::on(&hub);
    let id = hub.create(session_in(&folder)).unwrap();
    hub.send(&id, "die").unwrap();
    window.until("dead", |w| {
        w.items.last().is_some_and(|i| i.kind == Kind::Error)
    });
    let error = window.last();
    assert_eq!(error.title, "Claude stopped");
    assert!(
        error.text.contains('3') && error.text.contains("told to die"),
        "{error:?}"
    );
    assert_eq!((window.state, window.live.as_str()), (State::Stopped, ""));

    // It isn't lost for that.
    hub.send(&id, "hello").unwrap();
    window.until_said("You said: hello");
    hub.quit();
}

#[test]
fn a_failed_turn_is_told_once() {
    let folder = Folder::new();
    let hub = hub_in(&folder);
    let mut window = Window::on(&hub);
    let id = hub.create(session_in(&folder)).unwrap();
    hub.send(&id, "fail").unwrap();
    window.until("failed", |w| w.state == State::Idle && w.items.len() > 1);
    hub.send(&id, "hello").unwrap();
    window.until_said("You said: hello");
    let errors: Vec<_> = window
        .items
        .iter()
        .filter(|i| i.kind == Kind::Error)
        .collect();
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert_eq!(errors[0].title, "The turn failed");
    hub.quit();
}

#[test]
fn an_interrupt_withdraws_what_was_asked() {
    let folder = Folder::new();
    let hub = hub_in(&folder);
    let mut window = Window::on(&hub);
    let id = hub.create(session_in(&folder)).unwrap();
    hub.send(&id, "permission").unwrap();
    window.until("asked", |w| w.state == State::Waiting && w.needs == 1);
    hub.interrupt(&id).unwrap();
    window.until("interrupted", |w| w.state == State::Idle);
    assert_eq!(window.needs, 0);
    assert_eq!(*window.last(), Item::new(Kind::Note, "", "Interrupted"));
    hub.quit();
}

#[test]
fn what_cannot_be_done_is_said() {
    let folder = Folder::new();
    let hub = hub_in(&folder);
    let gone = NewSession {
        folder: folder.0.join("nowhere"),
        ..session_in(&folder)
    };
    assert!(hub.create(gone).unwrap_err().contains("nowhere"));
    let nameless = NewSession {
        name: " ".into(),
        ..session_in(&folder)
    };
    assert!(hub.create(nameless).is_err());
    assert!(hub.send("no-such-id", "hello").is_err());
    hub.quit();

    let missing = Config {
        claude: Some(folder.0.join("no-claude")),
        ..config(&folder)
    };
    let hub = Hub::start(missing).unwrap();
    let mut window = Window::on(&hub);
    let id = hub.create(session_in(&folder)).unwrap();
    assert!(
        hub.send(&id, "hello")
            .unwrap_err()
            .contains("did not start")
    );
    // The text stays with the window, so it isn't in the conversation.
    window.until("created", |w| w.state == State::Stopped);
    assert!(window.items.is_empty());
    hub.quit();
}

#[test]
fn only_one_hub() {
    let folder = Folder::new();
    let hub = hub_in(&folder);
    let second = Hub::start(config(&folder));
    assert!(matches!(second, Err(StartError::AlreadyRunning)));
    hub.quit();
    hub_in(&folder).quit();
}

#[test]
fn ending_the_hub_cuts_a_turn_short() {
    let folder = Folder::new();
    let hub = hub_in(&folder);
    let mut window = Window::on(&hub);
    let id = hub.create(session_in(&folder)).unwrap();
    hub.send(&id, "slow").unwrap();
    window.until("writing", |w| !w.live.is_empty());
    let asked = Instant::now();
    hub.quit();
    // The text takes four seconds.
    assert!(
        asked.elapsed() < Duration::from_secs(3),
        "{:?}",
        asked.elapsed()
    );
    window.until("stopped", |w| w.state == State::Stopped);
    assert_eq!(*window.last(), Item::new(Kind::Note, "", "Interrupted"));
}

#[test]
fn the_log_has_no_conversation() {
    let folder = Folder::new();
    let hub = hub_in(&folder);
    let mut window = Window::on(&hub);
    let id = hub.create(session_in(&folder)).unwrap();
    hub.send(&id, "secret plans").unwrap();
    window.until_said("You said: secret plans");
    hub.send(&id, "die").unwrap();
    window.until("dead", |w| w.state == State::Stopped);
    hub.quit();
    let log = std::fs::read_to_string(folder.0.join("data").join("hub.log")).unwrap();
    for what in [
        "hub started",
        "started as process",
        "turn ended, completed",
        "ended by itself",
        "hub ended",
    ] {
        assert!(log.contains(what), "{what} is not in\n{log}");
    }
    for private in ["secret", "Beställningar", "told to die"] {
        assert!(!log.contains(private), "{private} is in\n{log}");
    }
}

/// Every session as a window that has just opened gets it.
fn all(hub: &Hub, sessions: usize) -> Vec<Update> {
    let updates = hub.subscribe();
    let next = || updates.recv_timeout(Duration::from_secs(20)).unwrap();
    (0..sessions).map(|_| next()).collect()
}

#[test]
fn everything_is_back_after_a_restart() {
    let folder = Folder::new();
    let hub = hub_in(&folder);
    let mut window = Window::on(&hub);
    let parent = hub.create(session_in(&folder)).unwrap();
    let child = NewSession {
        name: "1412-gift-cards".into(),
        role: Role::Delivery,
        parent: Some(parent.clone()),
        ..session_in(&folder)
    };
    hub.create(child).unwrap();
    hub.send(&parent, "tool").unwrap();
    window.until_said("It says **Hello**.");
    hub.stop(&parent).unwrap();
    window.until("stopped", |w| w.state == State::Stopped);
    let before = all(&hub, 2);
    hub.quit();

    let hub = hub_in(&folder);
    assert_eq!(all(&hub, 2), before);
    let mut window = Window::on(&hub);
    hub.send(&parent, "count").unwrap();
    window.until("answered", |w| {
        w.items
            .iter()
            .any(|i| i.text == "You have sent 2 messages.")
    });
    hub.quit();
}

/// Windows can't remove a folder that a running process works in, which shows whether the session is gone.
/// Elsewhere this only checks that the hub can be killed, since nothing there ends the session at once.
#[test]
fn sessions_end_when_the_hub_is_killed() {
    let folder = Folder::new();
    let work = session_in(&folder).folder;
    let mut hub = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_hub_to_kill", "--ignored", "--nocapture"])
        .env("HUB_TO_KILL_IN", &folder.0)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let said = BufReader::new(hub.stdout.take().unwrap()).lines();
    assert!(
        said.map_while(Result::ok)
            .any(|l| l.contains("writing now"))
    );
    if cfg!(windows) {
        assert!(
            std::fs::remove_dir(&work).is_err(),
            "no session works there"
        );
    }
    hub.kill().unwrap();
    hub.wait().unwrap();
    // Less than the four seconds that the session would need to finish.
    let end = Instant::now() + Duration::from_secs(2);
    while let Err(e) = std::fs::remove_dir(&work) {
        assert!(Instant::now() < end, "the session is still there: {e}");
        std::thread::sleep(Duration::from_millis(50));
    }

    // The next hub has the conversation, and nothing that looks as if it were still going on.
    let hub = hub_in(&folder);
    let Update::Whole { session, items, .. } = all(&hub, 1).remove(0) else {
        panic!("a window gets whole sessions first");
    };
    assert_eq!(session.state, State::Stopped);
    assert_eq!(items, [Item::new(Kind::User, "", "slow")]);
    hub.quit();
}

#[test]
#[ignore = "run by sessions_end_when_the_hub_is_killed"]
fn a_hub_to_kill() {
    let Some(path) = std::env::var_os("HUB_TO_KILL_IN") else {
        return;
    };
    // The test that kills this one removes the folder.
    let folder = std::mem::ManuallyDrop::new(Folder(path.into()));
    let hub = hub_in(&folder);
    let mut window = Window::on(&hub);
    let id = hub.create(session_in(&folder)).unwrap();
    hub.send(&id, "slow").unwrap();
    window.until("writing", |w| !w.live.is_empty());
    println!("writing now");
    std::thread::sleep(Duration::from_secs(60));
}
