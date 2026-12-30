//! One Claude Code process: lines in, lines out, and a certain end.
use crate::job::Job;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command};
use std::sync::mpsc::{Receiver, RecvError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What is kept of the error output, in bytes.
const TAIL: usize = 2000;

pub enum Output {
    Line(Value),
    /// The process is gone, and nothing more comes.
    Ended {
        /// How it ended, and the end of its error output.
        why: String,
    },
}

/// Dropping it closes the process's input but doesn't wait for it.
pub struct Process {
    input: Option<Sender<String>>,
    keeper: Sender<Keep>,
    pub pid: u32,
}

enum Keep {
    OutputClosed,
    /// It no longer reads.
    InputBroke,
    StopWithin(Duration),
}

impl Process {
    /// `tell` gets everything from the process, on threads of the process's own.
    pub fn start(
        mut command: Command,
        tell: impl Fn(Output) + Clone + Send + 'static,
    ) -> std::io::Result<Self> {
        let mut child = command.spawn()?;
        let job = match Job::around(&child) {
            Ok(j) => j,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        let pid = child.id();
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let (keeper, kept) = channel();

        // Writing has a thread of its own, since a process that doesn't read would block it.
        let (input, lines) = channel::<String>();
        let broke = keeper.clone();
        std::thread::spawn(move || {
            for l in lines {
                if writeln!(stdin, "{l}").and_then(|()| stdin.flush()).is_err() {
                    let _ = broke.send(Keep::InputBroke);
                    return;
                }
            }
        });
        let (closed, tell_line) = (keeper.clone(), tell.clone());
        std::thread::spawn(move || {
            for l in BufReader::new(stdout).split(b'\n').map_while(Result::ok) {
                if let Ok(v) = serde_json::from_slice(&l) {
                    tell_line(Output::Line(v));
                }
            }
            let _ = closed.send(Keep::OutputClosed);
        });
        let (errors, all_read) = read_tail(stderr);
        std::thread::spawn(move || {
            let how = keep(child, job, &kept);
            let _ = all_read.recv_timeout(Duration::from_millis(500));
            let errors = String::from_utf8_lossy(&errors.lock().unwrap()).into_owned();
            let why = format!("{how}\n{}", errors.trim()).trim().to_string();
            tell(Output::Ended { why });
        });
        Ok(Process {
            input: Some(input),
            keeper,
            pid,
        })
    }

    pub fn write(&self, line: &Value) {
        // When it is on its way out, `Ended` tells.
        if let Some(i) = &self.input {
            let _ = i.send(line.to_string());
        }
    }

    /// Close its input, which is how Claude Code is told to end, and kill it if that takes too long.
    pub fn stop(&mut self, within: Duration) {
        self.input = None;
        let _ = self.keeper.send(Keep::StopWithin(within));
    }

    pub fn is_stopping(&self) -> bool {
        self.input.is_none()
    }
}

/// Wait for the end, and see to it that it comes.
fn keep(mut child: Child, job: Job, kept: &Receiver<Keep>) -> String {
    let mut heard = kept.recv();
    if let Ok(Keep::StopWithin(d)) = heard {
        heard = kept.recv_timeout(d).map_err(|_| RecvError);
    }
    // Its output is closed or its time is up. A healthy process is gone within moments.
    let mut status = None;
    for _ in 0..20 {
        status = child.try_wait().ok().flatten();
        if status.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if status.is_none() {
        let _ = child.kill();
        status = child.wait().ok();
    }
    // Ends what it left running, which would otherwise keep the conversation's folder busy.
    job.end();
    if !matches!(heard, Ok(Keep::OutputClosed)) {
        // The last lines may still be on their way.
        let _ = kept.recv_timeout(Duration::from_millis(500));
    }
    status.map_or("It ended in an unknown way".into(), |s| s.to_string())
}

type Tail = Arc<Mutex<Vec<u8>>>;

/// Collects the end of a stream. The receiver hears when all of it has been read.
fn read_tail(mut from: impl Read + Send + 'static) -> (Tail, Receiver<()>) {
    let tail = Tail::default();
    let (done, all_read) = channel();
    let into = tail.clone();
    std::thread::spawn(move || {
        let mut part = [0; 1024];
        while let Ok(n @ 1..) = from.read(&mut part) {
            let mut t = into.lock().unwrap();
            t.extend(&part[..n]);
            let cut = t.len().saturating_sub(TAIL);
            t.drain(..cut);
        }
        let _ = done.send(());
    });
    (tail, all_read)
}
