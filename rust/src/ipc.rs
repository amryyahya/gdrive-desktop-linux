//! Single instance: later launches and the file manager menu talk to the running app. Same
//! socket and messages as the Python version, so the two never run at the same time.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::paths;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Message {
    pub command: String,
    pub path: String,
}

/// False if no instance is running.
pub fn send(command: &str, path: &str) -> bool {
    let try_send = || -> Result<()> {
        let mut stream = UnixStream::connect(paths::socket("app"))?;
        stream.set_write_timeout(Some(Duration::from_secs(3)))?;
        let mut line = serde_json::to_vec(&Message { command: command.into(), path: path.into() })?;
        line.push(b'\n');
        stream.write_all(&line)?;
        Ok(())
    };
    try_send().is_ok()
}

/// Call only after `send` found no running instance: replaces a stale socket.
pub fn listen(handle: impl Fn(Message) + Send + 'static) -> Result<()> {
    let path = paths::socket("app");
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(path)?;
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            for line in BufReader::new(stream.take(64 * 1024)).lines().map_while(Result::ok) {
                if let Ok(message) = serde_json::from_str(&line) {
                    handle(message);
                }
            }
        }
    });
    Ok(())
}
