//! Line-delimited JSON over Unix sockets between the preview, an editor and
//! agents.
//!
//! The preview is the server: it binds one or two sockets (`--ipc` for editor
//! scroll sync, `--control` for agent commands), accepts any number of clients
//! and never blocks the UI thread on socket I/O. A dedicated thread reads each
//! client and forwards events over one shared channel; writes go through a
//! mutex-guarded registry and are best-effort.
//!
//! Editor -> preview: `{"v":1,"type":"sync","line":42}`, `{"v":1,"type":"close"}`
//! Preview -> editor: `{"v":1,"type":"ready"}`, `{"v":1,"type":"top","line":42,"block":7}`
//!
//! Control -> preview:
//!   `{"v":1,"type":"goto","page":12}`            PDF, 1-based
//!   `{"v":1,"type":"goto","page":12,"pos":0.25}` also land 25 % into the page
//!   `{"v":1,"type":"goto","line":42}`            Markdown, 1-based source line
//!   `{"v":1,"type":"highlight","text":"foo"}`    tint every match, no jump
//!   `{"v":1,"type":"highlight","text":"foo","jump":true}`
//!   `{"v":1,"type":"highlight","text":"Foo","case":"sensitive"}`
//!   `{"v":1,"type":"highlight","marks":[{"text":"a","color":"#f5a623"}]}`
//!   (a mark's tint is a wash: `alpha` defaults to 0.22 and is capped at 0.45)
//!   `{"v":1,"type":"clear"}`, `{"v":1,"type":"state"}`, `{"v":1,"type":"reload"}`
//! Preview -> control:
//!   `{"v":1,"type":"ready","role":"control"}`
//!   `{"v":1,"type":"ack","cmd":"goto","page":12,"pages":20}`
//!   `{"v":1,"type":"state","kind":"pdf",…}` / `{"v":1,"type":"error","message":…}`
//!
//! `line` is 1-based; `block` is 1-based and informational only.

use anyhow::{Context, Result};
use crossbeam_channel::Sender;
use docmodel::Rgb;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const ACCEPT_POLL: Duration = Duration::from_millis(20);
pub const V: u32 = 1;

pub type ClientId = u64;

/// Which socket a client connected to. Editor clients speak scroll sync,
/// control clients speak the command set above; both may send control
/// commands (the split only decides where `top` and `ready` go).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Editor,
    Control,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Editor => "editor",
            Role::Control => "control",
        }
    }
}

pub use crate::search::Case;

/// One tinted phrase. `color` is the agent's choice; it is applied as a wash
/// over the page/text background, never as a foreground or an opaque fill.
#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    pub text: String,
    pub case: Case,
    /// `None` lets the view use its accent colour.
    pub color: Option<Rgb>,
    /// Opacity of the wash, `0.05..=0.45`.
    pub alpha: f32,
}

pub const DEFAULT_ALPHA: f32 = 0.22;
pub const MAX_ALPHA: f32 = 0.45;

impl Mark {
    pub fn new(text: impl Into<String>) -> Mark {
        Mark {
            text: text.into(),
            case: Case::Smart,
            color: None,
            alpha: DEFAULT_ALPHA,
        }
    }

    /// Effective tint: the agent colour, or the theme accent.
    pub fn tint(&self, accent: Rgb) -> Rgb {
        self.color.unwrap_or(accent)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Goto {
    Page {
        /// 1-based page number.
        page: usize,
        /// Fraction of the page height to put at the top of the viewport.
        pos: Option<f32>,
    },
    /// 1-based Markdown source line.
    Line { line: usize },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Editor scroll sync (Markdown).
    Sync {
        line: usize,
    },
    Goto(Goto),
    Highlight {
        /// The complete annotation set; a new command replaces the old one.
        marks: Vec<Mark>,
        /// Move to the first match (`false` keeps the viewport put).
        jump: bool,
    },
    Clear,
    State,
    Reload,
    /// Editor is going away; drop that client.
    Close,
}

impl Command {
    /// Wire form, used by `docp ctl`.
    pub fn to_json(&self) -> String {
        let v = match self {
            Command::Sync { line } => json!({"v": V, "type": "sync", "line": line}),
            Command::Goto(Goto::Page { page, pos }) => match pos {
                Some(pos) => json!({"v": V, "type": "goto", "page": page, "pos": pos}),
                None => json!({"v": V, "type": "goto", "page": page}),
            },
            Command::Goto(Goto::Line { line }) => {
                json!({"v": V, "type": "goto", "line": line})
            }
            Command::Highlight { marks, jump } => json!({
                "v": V, "type": "highlight", "jump": jump,
                "marks": marks.iter().map(|m| json!({
                    "text": m.text,
                    "case": m.case.as_str(),
                    "color": m.color.map(|c| c.hex()),
                    "alpha": m.alpha,
                })).collect::<Vec<_>>(),
            }),
            Command::Clear => json!({"v": V, "type": "clear"}),
            Command::State => json!({"v": V, "type": "state"}),
            Command::Reload => json!({"v": V, "type": "reload"}),
            Command::Close => json!({"v": V, "type": "close"}),
        };
        v.to_string()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Connected {
        id: ClientId,
        role: Role,
    },
    Command {
        id: ClientId,
        role: Role,
        cmd: Command,
    },
    Disconnected {
        id: ClientId,
        role: Role,
    },
}

#[derive(Deserialize)]
struct Wire {
    #[serde(default)]
    #[allow(dead_code)]
    v: u32,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    line: Option<usize>,
    #[serde(default)]
    page: Option<usize>,
    #[serde(default)]
    pos: Option<f32>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    jump: Option<bool>,
    #[serde(default)]
    case: Option<String>,
    #[serde(default)]
    color: Option<String>,
    #[serde(default)]
    alpha: Option<f32>,
    #[serde(default)]
    marks: Option<Vec<WireMark>>,
}

#[derive(Deserialize)]
struct WireMark {
    text: String,
    #[serde(default)]
    case: Option<String>,
    #[serde(default)]
    color: Option<String>,
    #[serde(default)]
    alpha: Option<f32>,
}

fn wire_mark(
    text: String,
    case: Option<&str>,
    color: Option<&str>,
    alpha: Option<f32>,
) -> Option<Mark> {
    if text.is_empty() {
        return None;
    }
    let color = match color {
        Some(s) => Some(Rgb::parse(s)?),
        None => None,
    };
    Some(Mark {
        text,
        case: case.and_then(Case::parse).unwrap_or(Case::Smart),
        color,
        alpha: alpha.unwrap_or(DEFAULT_ALPHA).clamp(0.05, MAX_ALPHA),
    })
}

fn parse(line: &str) -> Option<Command> {
    let w: Wire = serde_json::from_str(line).ok()?;
    match w.kind.as_str() {
        "sync" => Some(Command::Sync {
            line: w.line.filter(|n| *n >= 1)?,
        }),
        "goto" => match (w.page, w.line) {
            (Some(page), None) if page >= 1 => Some(Command::Goto(Goto::Page {
                page,
                pos: w.pos.map(|p| p.clamp(0.0, 1.0)),
            })),
            (None, Some(line)) if line >= 1 => Some(Command::Goto(Goto::Line { line })),
            _ => None,
        },
        "highlight" => {
            let mut marks = Vec::new();
            for m in w.marks.unwrap_or_default() {
                marks.push(wire_mark(
                    m.text,
                    m.case.as_deref(),
                    m.color.as_deref(),
                    m.alpha,
                )?);
            }
            if let Some(text) = w.text {
                marks.push(wire_mark(
                    text,
                    w.case.as_deref(),
                    w.color.as_deref(),
                    w.alpha,
                )?);
            }
            if marks.is_empty() {
                return None;
            }
            Some(Command::Highlight {
                marks,
                jump: w.jump.unwrap_or(false),
            })
        }
        "clear" => Some(Command::Clear),
        "state" => Some(Command::State),
        "reload" => Some(Command::Reload),
        "close" => Some(Command::Close),
        _ => None,
    }
}

pub struct Ipc {
    path: PathBuf,
    role: Role,
    clients: Arc<Mutex<HashMap<ClientId, UnixStream>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Ipc {
    /// Bind `path` (replacing a stale socket) and forward client events to
    /// `events`. The socket is user-private (`0600`), so a control socket in a
    /// shared directory cannot be driven by another account.
    pub fn listen(path: &Path, role: Role, events: Sender<Event>) -> Result<Self> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("creating socket dir {}", dir.display()))?;
            }
        }
        if path.exists() {
            std::fs::remove_file(path)
                .with_context(|| format!("removing stale socket {}", path.display()))?;
        }
        let listener = UnixListener::bind(path)
            .with_context(|| format!("binding IPC socket {}", path.display()))?;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        listener.set_nonblocking(true)?;
        let clients: Arc<Mutex<HashMap<ClientId, UnixStream>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let next_id = Arc::new(AtomicU64::new(1));
        let thread = {
            let (clients, stop, next_id) = (clients.clone(), stop.clone(), next_id.clone());
            std::thread::Builder::new()
                .name(format!("docp-ipc-{}", role.as_str()))
                .spawn(move || serve(listener, role, clients, stop, next_id, events))
                .context("spawning IPC thread")?
        };
        Ok(Self {
            path: path.to_path_buf(),
            role,
            clients,
            stop,
            thread: Some(thread),
        })
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn send_ready(&self, id: ClientId) {
        let msg = json!({"v": V, "type": "ready", "role": self.role.as_str()});
        self.send(id, &msg.to_string());
    }

    /// `line` and `block` are 1-based.
    pub fn send_top(&self, line: usize, block: usize) {
        let msg = json!({"v": V, "type": "top", "line": line, "block": block});
        self.broadcast(&msg.to_string());
    }

    pub fn send_state(&self, id: ClientId, state: serde_json::Value) {
        self.send(id, &state.to_string());
    }

    pub fn send_ack(&self, id: ClientId, cmd: &str, extra: serde_json::Value) {
        let mut msg = json!({"v": V, "type": "ack", "cmd": cmd});
        if let (Some(dst), serde_json::Value::Object(src)) = (msg.as_object_mut(), extra) {
            dst.extend(src);
        }
        self.send(id, &msg.to_string());
    }

    pub fn send_error(&self, id: ClientId, message: impl ToString) {
        let msg = json!({"v": V, "type": "error", "message": message.to_string()});
        self.send(id, &msg.to_string());
    }

    /// Close one client (the editor may reconnect later).
    pub fn disconnect(&self, id: ClientId) {
        let stream = self.clients.lock().ok().and_then(|mut c| c.remove(&id));
        if let Some(s) = stream {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }

    fn send(&self, id: ClientId, msg: &str) {
        let line = wire_line(msg);
        let Ok(mut clients) = self.clients.lock() else {
            return;
        };
        let Some(stream) = clients.get_mut(&id) else {
            return;
        };
        if stream.write_all(line.as_bytes()).is_err() {
            clients.remove(&id);
        }
    }

    fn broadcast(&self, msg: &str) {
        let line = wire_line(msg);
        let Ok(mut clients) = self.clients.lock() else {
            return;
        };
        let mut dead = Vec::new();
        for (id, stream) in clients.iter_mut() {
            if stream.write_all(line.as_bytes()).is_err() {
                dead.push(*id);
            }
        }
        for id in dead {
            clients.remove(&id);
        }
    }
}

/// Every message on the wire is one newline-terminated line; `read_line`
/// clients would otherwise wait forever for the terminator.
fn wire_line(msg: &str) -> std::borrow::Cow<'_, str> {
    if msg.ends_with('\n') {
        std::borrow::Cow::Borrowed(msg)
    } else {
        std::borrow::Cow::Owned(format!("{msg}\n"))
    }
}

impl Drop for Ipc {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut clients) = self.clients.lock() {
            for (_, s) in clients.drain() {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
        // Do not join: a reader may be parked in a blocking read on a client
        // that is still connected. A detached thread exits with the process.
        let _ = self.thread.take();
        let _ = std::fs::remove_file(&self.path);
    }
}

fn serve(
    listener: UnixListener,
    role: Role,
    clients: Arc<Mutex<HashMap<ClientId, UnixStream>>>,
    stop: Arc<AtomicBool>,
    next_id: Arc<AtomicU64>,
    events: Sender<Event>,
) {
    while !stop.load(Ordering::Relaxed) {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(ACCEPT_POLL);
                continue;
            }
            Err(_) => break,
        };
        let _ = stream.set_nonblocking(false);
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        // A writer clone goes into the registry; the reader thread owns the
        // original so a half-dead client cannot wedge everyone else.
        let Ok(writer) = stream.try_clone() else {
            continue;
        };
        let _ = writer.set_nonblocking(false);
        if let Ok(mut c) = clients.lock() {
            c.insert(id, writer);
        }
        if events.send(Event::Connected { id, role }).is_err() {
            break;
        }
        let (threads, stop2, clients2) = (events.clone(), stop.clone(), clients.clone());
        let _ = std::thread::Builder::new()
            .name(format!("docp-ipc-client-{id}"))
            .spawn(move || {
                for line in BufReader::new(stream).lines() {
                    let Ok(line) = line else { break };
                    if let Some(cmd) = parse(&line) {
                        if threads.send(Event::Command { id, role, cmd }).is_err() {
                            break;
                        }
                    }
                    if stop2.load(Ordering::Relaxed) {
                        break;
                    }
                }
                if let Ok(mut c) = clients2.lock() {
                    c.remove(&id);
                }
                let _ = threads.send(Event::Disconnected { id, role });
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::unbounded;

    fn socket(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("docp-ipc-test-{}-{name}.sock", std::process::id()))
    }

    #[test]
    fn parses_known_messages_only() {
        assert_eq!(
            parse("{\"v\":1,\"type\":\"sync\",\"line\":42}"),
            Some(Command::Sync { line: 42 })
        );
        assert_eq!(parse("{\"v\":1,\"type\":\"close\"}"), Some(Command::Close));
        assert_eq!(parse("{\"v\":1,\"type\":\"clear\"}"), Some(Command::Clear));
        assert_eq!(parse("{\"v\":1,\"type\":\"state\"}"), Some(Command::State));
        assert_eq!(parse("{\"type\":\"sync\"}"), None);
        assert_eq!(parse("{\"type\":\"goto\",\"page\":0}"), None);
        assert_eq!(parse("{\"type\":\"goto\"}"), None);
        assert_eq!(parse("{\"type\":\"highlight\",\"text\":\"\"}"), None);
        assert_eq!(
            parse("{\"type\":\"highlight\",\"text\":\"a\",\"color\":\"nope\"}"),
            None
        );
        assert_eq!(parse("{\"type\":\"nope\"}"), None);
        assert_eq!(parse("not json"), None);
    }

    #[test]
    fn parses_goto_and_highlight_options() {
        assert_eq!(
            parse("{\"type\":\"goto\",\"page\":12}"),
            Some(Command::Goto(Goto::Page {
                page: 12,
                pos: None
            }))
        );
        assert_eq!(
            parse("{\"type\":\"goto\",\"page\":12,\"pos\":0.25}"),
            Some(Command::Goto(Goto::Page {
                page: 12,
                pos: Some(0.25)
            }))
        );
        assert_eq!(
            parse("{\"type\":\"goto\",\"line\":42}"),
            Some(Command::Goto(Goto::Line { line: 42 }))
        );
        assert_eq!(
            parse("{\"type\":\"highlight\",\"text\":\"foo\"}"),
            Some(Command::Highlight {
                marks: vec![Mark::new("foo")],
                jump: false
            })
        );
        assert_eq!(
            parse("{\"type\":\"highlight\",\"text\":\"Foo\",\"jump\":true,\"case\":\"sensitive\"}"),
            Some(Command::Highlight {
                marks: vec![Mark {
                    text: "Foo".into(),
                    case: Case::Sensitive,
                    color: None,
                    alpha: DEFAULT_ALPHA,
                }],
                jump: true
            })
        );
        assert_eq!(
            parse(
                "{\"type\":\"highlight\",\"marks\":[{\"text\":\"a\",\"color\":\"#f5a623\",\"alpha\":0.9}]}"
            ),
            Some(Command::Highlight {
                marks: vec![Mark {
                    text: "a".into(),
                    case: Case::Smart,
                    color: Some(Rgb(0xf5, 0xa6, 0x23)),
                    alpha: MAX_ALPHA,
                }],
                jump: false
            })
        );
    }

    #[test]
    fn round_trips_through_json() {
        for cmd in [
            Command::Goto(Goto::Page {
                page: 3,
                pos: Some(0.5),
            }),
            Command::Goto(Goto::Line { line: 9 }),
            Command::Highlight {
                marks: vec![Mark {
                    text: "a\"b".into(),
                    case: Case::Insensitive,
                    color: Some(Rgb(1, 2, 3)),
                    alpha: 0.3,
                }],
                jump: true,
            },
            Command::Clear,
            Command::State,
            Command::Reload,
        ] {
            assert_eq!(parse(&cmd.to_json()), Some(cmd));
        }
    }

    #[test]
    fn control_client_round_trip() {
        let path = socket("ctl");
        let (tx, rx) = unbounded();
        let server = Ipc::listen(&path, Role::Control, tx).unwrap();

        let mut client = UnixStream::connect(&path).unwrap();
        let Event::Connected { id, role } = rx.recv_timeout(Duration::from_secs(2)).unwrap() else {
            panic!("expected Connected");
        };
        assert_eq!(role, Role::Control);
        server.send_ready(id);

        let mut line = String::new();
        BufReader::new(client.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert!(line.contains("\"type\":\"ready\""), "{line}");
        assert!(line.contains("\"role\":\"control\""), "{line}");

        client
            .write_all(b"{\"v\":1,\"type\":\"goto\",\"page\":7}\n")
            .unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Event::Command {
                id,
                role: Role::Control,
                cmd: Command::Goto(Goto::Page { page: 7, pos: None })
            }
        );

        server.send_ack(id, "goto", json!({"page": 7, "pages": 20}));
        drop(client);
        // The reader notices EOF and drops the client.
        let mut saw_drop = false;
        while let Ok(ev) = rx.recv_timeout(Duration::from_secs(2)) {
            if matches!(ev, Event::Disconnected { .. }) {
                saw_drop = true;
                break;
            }
        }
        assert!(saw_drop);
        drop(server);
        assert!(!path.exists());
    }

    #[test]
    fn editor_and_control_clients_coexist() {
        let path = socket("multi");
        let (tx, rx) = unbounded();
        let server = Ipc::listen(&path, Role::Editor, tx).unwrap();

        let editor = UnixStream::connect(&path).unwrap();
        let Event::Connected { id: editor_id, .. } =
            rx.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("expected Connected");
        };
        let mut agent = UnixStream::connect(&path).unwrap();
        let Event::Connected { id: agent_id, .. } =
            rx.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("expected Connected");
        };

        server.send_top(42, 7);
        let mut line = String::new();
        BufReader::new(editor.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert!(line.contains("\"type\":\"top\""), "{line}");

        agent.write_all(b"{\"type\":\"state\"}\n").unwrap();
        let ev = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            ev,
            Event::Command {
                id,
                cmd: Command::State,
                ..
            } if id == agent_id
        ));
        assert_ne!(editor_id, agent_id);
    }
}
