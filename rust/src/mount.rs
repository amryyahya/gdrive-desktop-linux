//! Keeps the Drive mounted: a supervisor thread starts rclone, watches it, restarts it
//! and reports activity.

use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use serde_json::{json, Value};

use crate::settings::{self, Shared};
use crate::util::{self, lock};
use crate::{paths, rclone, Activity, Event, Sink};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Stopped,
    Starting,
    Mounted,
    Stopping,
    Error,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub phase: Phase,
    pub message: String,
    pub pending_uploads: usize,
    /// rclone's process id while it runs
    pub pid: Option<u32>,
}

const RETRY_SECONDS: [u64; 5] = [5, 15, 30, 60, 120];
const POLL: Duration = Duration::from_millis(1500);

/// (device, fstype) if something is mounted exactly at `path`. Never touches the path
/// itself, which would hang or fail on a dead FUSE mount.
pub fn mount_entry(path: &str) -> Option<(String, String)> {
    let want = util::absolute(Path::new(path));
    let table = std::fs::read("/proc/self/mounts").ok()?;
    let table = String::from_utf8_lossy(&table);
    let mut found = None;
    for line in table.lines() {
        let mut parts = line.split(' ').map(unescape);
        if let (Some(device), Some(target), Some(fstype)) = (parts.next(), parts.next(), parts.next()) {
            if Path::new(&target) == want {
                found = Some((device, fstype));
            }
        }
    }
    found
}

/// The mount table writes spaces and the like as \040.
fn unescape(field: &str) -> String {
    let bytes = field.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(bytes.len()), 0);
    while i < bytes.len() {
        let code = (bytes[i] == b'\\')
            .then(|| bytes.get(i + 1..i + 4))
            .flatten()
            .and_then(|d| u8::from_str_radix(std::str::from_utf8(d).ok()?, 8).ok());
        out.push(code.unwrap_or(bytes[i]));
        i += if code.is_some() { 4 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn unmount(path: &str) {
    if let Err(e) = Command::new("fusermount3").args(["-u", "-z", path]).stderr(Stdio::null()).status() {
        log::warn!("fusermount3: {e}");
    }
}

/// Folder that a line of rclone's debug log says is being listed.
fn opened_folder(line: &str) -> Option<String> {
    // Checked as text first: there is a line for every block read from a file.
    if !line.contains(r#""msg":"ReadDirAll: ""#) {
        return None;
    }
    Some(serde_json::from_str::<Value>(line).ok()?["object"].as_str()?.trim_matches('/').to_string())
}

enum Cmd {
    Start,
    Restart,
    Stop(Sender<()>),
    Bandwidth,
}

#[derive(Clone)]
pub struct MountManager {
    tx: Sender<Cmd>,
    /// Commands not yet picked up. While above zero, slow startup steps give way.
    waiting: Arc<AtomicUsize>,
    status: Arc<Mutex<Status>>,
}

impl MountManager {
    pub fn new(settings: Shared, sink: Sink) -> Self {
        let (tx, rx) = channel();
        let (waiting, status) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(Status::default())));
        let supervisor = Supervisor {
            settings, sink, rx,
            waiting: waiting.clone(),
            status: status.clone(),
            child: None,
            mountpoint: String::new(),
            tail: Arc::default(),
            failures: 0,
            retry_at: None,
            last_poll: Instant::now(),
            seen: HashSet::new(),
            transfers: Vec::new(),
        };
        std::thread::spawn(move || supervisor.run());
        Self { tx, waiting, status }
    }

    fn send(&self, cmd: Cmd) {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let _ = self.tx.send(cmd);
    }

    pub fn status(&self) -> Status {
        lock(&self.status).clone()
    }

    pub fn start(&self) {
        self.send(Cmd::Start);
    }

    pub fn restart(&self) {
        self.send(Cmd::Restart);
    }

    /// Unmount and wait until that is done. Can take several seconds.
    pub fn stop(&self) {
        let (done, wait) = channel();
        self.send(Cmd::Stop(done));
        let _ = wait.recv();
    }

    pub fn apply_bwlimit(&self) {
        let _ = self.tx.send(Cmd::Bandwidth);
    }
}

struct Supervisor {
    settings: Shared,
    sink: Sink,
    rx: Receiver<Cmd>,
    waiting: Arc<AtomicUsize>,
    status: Arc<Mutex<Status>>,
    child: Option<Child>,
    /// As used by the running process; the setting may already differ.
    mountpoint: String,
    /// Last few lines rclone logged, to explain a failure.
    tail: Arc<Mutex<Vec<String>>>,
    failures: usize,
    retry_at: Option<Instant>,
    last_poll: Instant,
    seen: HashSet<(String, String)>,
    transfers: Vec<String>,
}

impl Supervisor {
    fn run(mut self) {
        loop {
            let idle = self.child.is_none() && self.retry_at.is_none();
            let nap = Duration::from_millis(if idle { 60_000 } else { 200 });
            let cmd = match self.rx.recv_timeout(nap) {
                Ok(cmd) => cmd,
                Err(RecvTimeoutError::Timeout) => {
                    self.tick();
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return self.stop(),
            };
            if !matches!(cmd, Cmd::Bandwidth) {
                self.waiting.fetch_sub(1, Ordering::SeqCst);
            }
            match cmd {
                Cmd::Start => {
                    if self.child.is_none() {
                        self.launch();
                    }
                }
                Cmd::Restart => {
                    self.stop();
                    self.failures = 0;
                    self.launch();
                }
                Cmd::Stop(done) => {
                    self.stop();
                    let _ = done.send(());
                }
                Cmd::Bandwidth => {
                    let rate = lock(&self.settings).bwlimit();
                    if self.phase() == Phase::Mounted {
                        if let Err(e) = rclone::mount_rc("core/bwlimit", json!({ "rate": rate })) {
                            log::warn!("bandwidth limit: {e}");
                        }
                    }
                }
            }
        }
    }

    fn phase(&self) -> Phase {
        lock(&self.status).phase
    }

    fn set(&self, phase: Phase, message: &str) {
        {
            let mut status = lock(&self.status);
            if status.phase == phase && status.message == message {
                return;
            }
            status.phase = phase;
            status.message = message.into();
        }
        log::info!("mount: {phase:?} {message}");
        (self.sink)(Event::MountChanged);
    }

    fn launch(&mut self) {
        self.retry_at = None;
        if lock(&self.settings).account.is_empty() {
            return;
        }
        self.set(Phase::Starting, "Connecting to Google Drive…");
        self.mountpoint = lock(&self.settings).mountpoint.clone();
        match self.prepare().and_then(|()| self.spawn()) {
            Ok(()) => {}
            // Another command is waiting and decides what happens next.
            Err(_) if self.interrupted() => self.set(Phase::Stopped, ""),
            Err(e) => self.fail(&e.to_string()),
        }
    }

    fn interrupted(&self) -> bool {
        self.waiting.load(Ordering::SeqCst) > 0
    }

    /// Clean up leftovers and write the helper remote.
    fn prepare(&self) -> Result<()> {
        let s = lock(&self.settings).clone();
        let path = &self.mountpoint;
        if let Some((device, fstype)) = mount_entry(path) {
            if fstype != "fuse.rclone" || !device.starts_with(&rclone::mount_remote(&s.account)) {
                bail!("{path} is already used by another mount ({device})");
            }
            // Left behind by a crash of this app. Unsent uploads resume from the cache.
            let _ = rclone::mount_rc("core/quit", rclone::no_params());
            let deadline = Instant::now() + Duration::from_secs(5);
            while mount_entry(path).is_some() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
            if mount_entry(path).is_some() {
                unmount(path);
            }
        }
        let _ = std::fs::remove_file(paths::socket("mount"));
        std::fs::create_dir_all(path)?;
        if std::fs::read_dir(path)?.next().is_some() {
            bail!("{path} is not empty. Choose an empty folder in Settings.");
        }
        let drives = if s.show_shared_drives {
            rclone::shared_drives(&s.account, &|| self.interrupted())?
        } else {
            Vec::new()
        };
        let upstreams = rclone::build_upstreams(&s.account, s.show_shared_with_me, &drives, &s.account_computers());
        rclone::save_mount_remote(&s.account, &upstreams)?;
        settings::update(&self.settings, |s| s.upstreams = upstreams.into_iter().collect());
        Ok(())
    }

    fn spawn(&mut self) -> Result<()> {
        let mut config = lock(&self.settings).clone();
        config.mountpoint = self.mountpoint.clone();
        let mut child = rclone::command().args(rclone::mount_args(&config)).stderr(Stdio::piped()).spawn()?;
        self.tail = Arc::default();
        self.seen.clear();
        if let Some(stderr) = child.stderr.take() {
            let (tail, sink) = (self.tail.clone(), self.sink.clone());
            std::thread::spawn(move || {
                for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
                    let line = String::from_utf8_lossy(&line).into_owned();
                    if line.contains(r#""level":"debug""#) || line.contains(r#""level":"info""#) {
                        if let Some(folder) = opened_folder(&line) {
                            sink(Event::FolderOpened(folder));
                        }
                        continue;
                    }
                    if let Ok(v) = serde_json::from_str::<Value>(&line) {
                        log::info!("rclone mount: {} {}", v["object"].as_str().unwrap_or(""), v["msg"].as_str().unwrap_or(""));
                    }
                    let mut tail = lock(&tail);
                    if tail.len() >= 20 {
                        tail.remove(0);
                    }
                    tail.push(line);
                }
            });
        }
        lock(&self.status).pid = Some(child.id());
        self.child = Some(child);
        Ok(())
    }

    fn tick(&mut self) {
        let Some(child) = &mut self.child else {
            if self.retry_at.is_some_and(|t| Instant::now() >= t) {
                self.launch();
            }
            return;
        };
        if !matches!(child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(50)); // let the log reader catch up
            self.gone();
            let tail = lock(&self.tail).join("\n");
            self.fail(&rclone::friendly_error(&rclone::clean_error(&tail)));
        } else if self.phase() == Phase::Starting {
            if mount_entry(&self.mountpoint).is_some() {
                self.failures = 0;
                self.set(Phase::Mounted, "");
            }
        } else if self.last_poll.elapsed() >= POLL {
            self.last_poll = Instant::now();
            if let Err(e) = self.poll() {
                log::debug!("status: {e}");
            }
        }
    }

    fn fail(&mut self, message: &str) {
        let delay = RETRY_SECONDS[self.failures.min(RETRY_SECONDS.len() - 1)];
        self.failures += 1;
        self.retry_at = Some(Instant::now() + Duration::from_secs(delay));
        self.set(Phase::Error, message);
    }

    /// The process has ended: tidy up after it.
    fn gone(&mut self) {
        self.child = None;
        {
            let mut status = lock(&self.status);
            status.pending_uploads = 0;
            status.pid = None;
        }
        self.show_transfers(Vec::new());
        if mount_entry(&self.mountpoint).is_some() {
            unmount(&self.mountpoint); // e.g. a file was open, so rclone couldn't
        }
    }

    fn stop(&mut self) {
        self.retry_at = None;
        if let Some(mut child) = self.child.take() {
            self.set(Phase::Stopping, "Disconnecting…");
            util::stop_child(&mut child, Duration::from_secs(15));
            self.gone();
        }
        self.set(Phase::Stopped, "");
    }

    fn show_transfers(&mut self, lines: Vec<String>) {
        if lines != self.transfers {
            self.transfers = lines.clone();
            (self.sink)(Event::Transfers(lines));
        }
    }

    fn poll(&mut self) -> Result<()> {
        let stats = rclone::mount_rc("core/stats", rclone::no_params())?;
        let queue = rclone::mount_rc("vfs/queue", rclone::no_params())?;
        let done = rclone::mount_rc("core/transferred", rclone::no_params())?;
        let list = |v: &Value, key: &str| v[key].as_array().cloned().unwrap_or_default();
        let text = |v: &Value, key: &str| v[key].as_str().unwrap_or_default().to_string();
        let uploads = |v: &Value| v["dstFs"].as_str().is_some_and(|s| !s.is_empty());

        let queue = list(&queue, "queue");
        lock(&self.status).pending_uploads = queue.len();
        let mut lines: Vec<String> = list(&stats, "transferring").iter().take(5).map(|t| {
            format!("{} {} — {}% at {}/s", if uploads(t) { "Uploading" } else { "Downloading" },
                    util::file_name(&text(t, "name")), t["percentage"].as_i64().unwrap_or(0),
                    util::human_size(t["speed"].as_f64().unwrap_or(0.0)))
        }).collect();
        let held: Vec<_> = queue.iter().filter(|q| q["uploading"] != true).collect();
        if !held.is_empty() {
            let retried = held.iter().filter(|q| q["tries"].as_i64().unwrap_or(0) > 0).count();
            let note = if retried > 0 { format!(" ({retried} being retried)") } else { String::new() };
            lines.push(format!("{} waiting to upload{note}", held.len()));
        }
        self.show_transfers(lines);

        let (mut fresh, mut seen) = (Vec::new(), HashSet::new());
        for t in list(&done, "transferred") {
            let key = (text(&t, "name"), text(&t, "completed_at"));
            if !self.seen.contains(&key) && t["checked"] != true {
                fresh.push(Activity {
                    action: if uploads(&t) { "Uploaded" } else { "Downloaded" },
                    name: key.0.clone(),
                    size: t["size"].as_i64().unwrap_or(0),
                    error: text(&t, "error"),
                });
            }
            seen.insert(key);
        }
        self.seen = seen; // rclone only reports the most recent ones, so this stays small
        if !fresh.is_empty() {
            (self.sink)(Event::Activity(fresh));
        }
        Ok(())
    }
}
