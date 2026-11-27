//! `docp ctl`: a tiny client for the preview's control socket.
//!
//! It writes one command line, waits for the matching `ack`/`state`/`error`
//! and prints the reply as compact JSON on stdout, so both humans and agents
//! can use it without a second dependency.

use crate::ipc::Command;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(5);

/// Send `cmd`, wait up to `timeout` for a terminal reply.
///
/// Replies print as one JSON object per line. A `ready` (sent on connect) and
/// unsolicited `top` messages are ignored; an `error` reply becomes a failure.
pub fn run(socket: &Path, cmd: &Command, timeout: Duration, quiet: bool) -> Result<()> {
    exchange(socket, &cmd.to_json(), timeout, quiet)
}

/// Send an already-serialized JSON command (`docp ctl raw`).
pub fn send_raw(socket: &Path, json: &str, timeout: Duration, quiet: bool) -> Result<()> {
    exchange(socket, json, timeout, quiet)
}

fn exchange(socket: &Path, json: &str, timeout: Duration, quiet: bool) -> Result<()> {
    let mut stream = UnixStream::connect(socket).with_context(|| {
        format!(
            "connecting to {} (is docp running with --control?)",
            socket.display()
        )
    })?;
    stream.set_read_timeout(Some(POLL))?;
    stream.write_all(format!("{json}\n").as_bytes())?;
    stream.flush()?;

    let deadline = Instant::now() + timeout;
    let mut pending: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => bail!("control socket closed before replying"),
            Ok(n) => {
                pending.extend_from_slice(&buf[..n]);
                while let Some(end) = pending.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = pending.drain(..=end).collect();
                    let line = String::from_utf8_lossy(&line);
                    let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
                        continue;
                    };
                    match v.get("type").and_then(Value::as_str) {
                        Some("ready") | Some("top") => continue,
                        Some("error") => {
                            if !quiet {
                                println!("{v}");
                            }
                            bail!(
                                "{}",
                                v.get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("preview rejected the command")
                            );
                        }
                        Some("ack") | Some("state") => {
                            if !quiet {
                                println!("{v}");
                            }
                            return Ok(());
                        }
                        _ => continue,
                    }
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                std::thread::sleep(POLL);
            }
            Err(e) => return Err(e).context("reading the control reply"),
        }
        if Instant::now() >= deadline {
            bail!(
                "no reply from {} within {}ms",
                socket.display(),
                timeout.as_millis()
            );
        }
    }
}
