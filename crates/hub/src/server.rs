//! Lets windows reach the hub, over a socket that only listens on this computer and asks for a token.
use crate::hub::{Config, Hub, StartError};
use hub_core::wire::{ADDRESS_FILE, Address, FromHub, Numbered};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

/// How long a new connection has to give its token.
const TIME_TO_GREET: Duration = Duration::from_secs(5);
/// Lines that may wait for a window that doesn't read. After that it has to connect again.
const BACKLOG: usize = 10_000;

pub struct Server {
    hub: Arc<Hub>,
    address: Address,
    address_file: PathBuf,
    connections: Connections,
    ended: Arc<AtomicBool>,
}

/// Open sockets, to close when the hub ends.
type Connections = Arc<Mutex<HashMap<Uuid, TcpStream>>>;

impl Server {
    pub fn start(config: Config) -> Result<Self, StartError> {
        let address_file = config.data.join(ADDRESS_FILE);
        let hub = Arc::new(Hub::start(config)?);
        let listener = TcpListener::bind("127.0.0.1:0").map_err(StartError::Io)?;
        let address = Address {
            port: listener.local_addr().map_err(StartError::Io)?.port(),
            token: Uuid::new_v4().to_string(),
        };
        let server = Server {
            hub: hub.clone(),
            address: address.clone(),
            address_file,
            connections: Connections::default(),
            ended: Arc::default(),
        };
        let (connections, ended) = (server.connections.clone(), server.ended.clone());
        std::thread::spawn(move || {
            for socket in listener.incoming().flatten() {
                if ended.load(Ordering::Relaxed) {
                    return;
                }
                let (hub, token) = (hub.clone(), address.token.clone());
                let connections = connections.clone();
                std::thread::spawn(move || {
                    let id = Uuid::new_v4();
                    // It only fails when the window has gone.
                    let _ = serve(&hub, socket, &token, &connections, id);
                    if let Some(s) = connections.lock().unwrap().remove(&id) {
                        let _ = s.shutdown(Shutdown::Both);
                    }
                });
            }
        });
        server.write_address().map_err(StartError::Io)?;
        Ok(server)
    }

    /// In one step, so that a window never reads half of it.
    fn write_address(&self) -> std::io::Result<()> {
        let new = self.address_file.with_extension("new");
        std::fs::write(&new, serde_json::to_vec(&self.address)?)?;
        std::fs::rename(new, &self.address_file)
    }

    /// Returns when a window has asked the hub to quit and every session has ended.
    pub fn wait(self) {
        self.hub.wait();
        let _ = std::fs::remove_file(&self.address_file);
        self.ended.store(true, Ordering::Relaxed);
        // Wakes the thread that waits for connections.
        let _ = TcpStream::connect(("127.0.0.1", self.address.port));
        for s in self.connections.lock().unwrap().values() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

fn serve(
    hub: &Hub,
    mut socket: TcpStream,
    token: &str,
    connections: &Connections,
    id: Uuid,
) -> std::io::Result<()> {
    let mut lines = BufReader::new(socket.try_clone()?);
    lines.get_ref().set_read_timeout(Some(TIME_TO_GREET))?;
    // The first line has to be the token, so a web page's request to this port ends here.
    let mut first = String::new();
    (&mut lines).take(200).read_line(&mut first)?;
    if first.trim_end() != token {
        return Ok(());
    }
    // On the copy that reads: on Windows each copy of a socket has its own timeout.
    lines.get_ref().set_read_timeout(None)?;
    connections.lock().unwrap().insert(id, socket.try_clone()?);

    let (out, queued) = sync_channel::<String>(BACKLOG);
    let closing = socket.try_clone()?;
    std::thread::spawn(move || {
        for line in queued {
            if writeln!(socket, "{line}").is_err() {
                break;
            }
        }
        // Neither side should go on believing in half a connection.
        let _ = socket.shutdown(Shutdown::Both);
    });
    tell(&out, &FromHub::Hello(env!("CARGO_PKG_VERSION").into()));
    let updates = out.clone();
    hub.subscribe(move |u| {
        let taken = tell(&updates, &FromHub::Update(u.clone()));
        if !taken {
            let _ = closing.shutdown(Shutdown::Both);
        }
        taken
    });

    for line in lines.lines() {
        let Ok(asked) = serde_json::from_str::<Numbered>(&line?) else {
            // A window of another version. An answer needs a number, so there is none to give.
            continue;
        };
        if !tell(&out, &FromHub::Reply(asked.n, hub.ask(asked.request))) {
            break;
        }
    }
    Ok(())
}

/// False when the window is gone or doesn't read.
fn tell(out: &SyncSender<String>, what: &FromHub) -> bool {
    serde_json::to_string(what).is_ok_and(|line| out.try_send(line).is_ok())
}
