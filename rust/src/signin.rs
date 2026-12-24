//! Google sign-in, delegated to rclone's OAuth flow. Driven over rclone's RC socket rather
//! than its command line, so the client secret never shows up in the process list.

use std::io::{BufRead, BufReader};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use serde_json::json;

use crate::util::lock;
use crate::{paths, rclone};

#[derive(Clone, Debug, PartialEq)]
pub enum Progress {
    /// Address to show in case no browser opened
    Link(String),
    Done(Result<String, String>),
}

#[derive(Clone, Debug, Default)]
pub struct Details {
    pub name: String,
    pub client_id: String,
    pub client_secret: String,
    /// Sign in again with an existing account instead of creating one
    pub renew: bool,
}

pub fn valid_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// A sign-in in progress. Dropping it cancels.
pub struct SignIn {
    cancelled: Arc<AtomicBool>,
    child: Arc<Mutex<Child>>,
    thread: Option<JoinHandle<()>>,
}

impl SignIn {
    /// `report` is called from another thread, and not at all after a cancellation.
    pub fn start(details: Details, report: impl Fn(Progress) + Send + Sync + 'static) -> Result<Self> {
        let socket = paths::socket("signin");
        let _ = std::fs::remove_file(&socket);
        let mut child = rclone::command()
            .args(["rcd", "--rc-addr", &format!("unix://{}", socket.display()), "--rc-no-auth", "--ask-password=false"])
            .stderr(Stdio::piped())
            .spawn()?;
        let stderr = child.stderr.take();
        let child = Arc::new(Mutex::new(child));
        let cancelled = Arc::new(AtomicBool::new(false));
        let report = {
            let cancelled = cancelled.clone();
            Arc::new(move |p| if !cancelled.load(Ordering::SeqCst) { report(p) })
        };
        if let Some(stderr) = stderr {
            let report = report.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if let Some(link) = find_link(&line) {
                        report(Progress::Link(link));
                    }
                }
            });
        }
        let thread = {
            let child = child.clone();
            std::thread::spawn(move || {
                let mut created = false;
                let result = authorize(&details, &socket, &mut created);
                {
                    let mut child = lock(&child);
                    let _ = child.kill();
                    let _ = child.wait();
                }
                if result.is_err() && created {
                    discard(&details.name);
                }
                report(Progress::Done(result.map(|()| details.name).map_err(|e| e.to_string())));
            })
        };
        Ok(Self { cancelled, child, thread: Some(thread) })
    }

    pub fn pid(&self) -> u32 {
        lock(&self.child).id()
    }
}

impl Drop for SignIn {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let _ = lock(&self.child).kill(); // makes the pending call in the thread fail
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn find_link(line: &str) -> Option<String> {
    let link = &line[line.find("http://127.0.0.1:")?..];
    let link = link.split(|c: char| c.is_whitespace() || c == '"').next()?;
    link.contains("/auth?state=").then(|| link.to_string())
}

fn authorize(d: &Details, socket: &std::path::Path, created: &mut bool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        if Instant::now() > deadline {
            bail!("rclone did not start");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut parameters = json!({});
    if !d.client_id.is_empty() {
        parameters["client_id"] = json!(d.client_id);
        parameters["client_secret"] = json!(d.client_secret);
    }
    if d.renew {
        parameters["config_refresh_token"] = json!("true");
        rclone::rc(socket, "config/update", json!({ "name": d.name, "parameters": parameters }), None)?;
    } else {
        if rclone::remote_names()?.contains(&d.name) {
            bail!("An rclone remote named “{}” already exists.", d.name);
        }
        *created = true;
        parameters["scope"] = json!("drive");
        rclone::rc(socket, "config/create", json!({ "name": d.name, "type": "drive", "parameters": parameters }), None)?;
    }
    if !rclone::accounts()?.iter().any(|a| a.name == d.name) {
        bail!("Google sign-in was not completed");
    }
    Ok(())
}

/// rclone saves the remote before the browser step; drop it if that never finished.
fn discard(name: &str) {
    let unfinished = || -> Result<bool> {
        Ok(rclone::remote_names()?.contains(name) && !rclone::accounts()?.iter().any(|a| a.name == name))
    };
    if unfinished().unwrap_or(false) {
        if let Err(e) = rclone::delete_remote(name) {
            log::warn!("removing unfinished account: {e}");
        }
    }
}
