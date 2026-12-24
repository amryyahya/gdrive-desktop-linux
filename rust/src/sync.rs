//! Two-way folder sync built on `rclone bisync`, run one folder at a time by a manager
//! thread to stay within Google's per-user request quota.

use std::ffi::OsStr;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use notify::event::{AccessKind, AccessMode, ModifyKind};
use notify::{EventKind, RecursiveMode, Watcher};
use serde_json::Value;

use crate::settings::{self, Settings, Shared, SyncPair};
use crate::util::{self, lock};
use crate::{paths, rclone, Activity, Event, Sink};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Idle,
    Queued,
    Syncing,
    Error,
    // The rest wait for a decision by the user; nothing runs automatically.
    MassDelete,
    EmptySide,
    NeedsMerge,
}

impl State {
    pub fn needs_attention(self) -> bool {
        matches!(self, State::MassDelete | State::EmptySide | State::NeedsMerge)
    }
}

pub const BACKUP_DAYS: i64 = 30;
/// Quiet time after a local change before syncing.
const SETTLE: Duration = Duration::from_secs(3);

/// Where local files go when a sync deletes or replaces them.
pub fn backup_root(pair_id: &str) -> PathBuf {
    paths::data_dir().join("backups").join(pair_id)
}

pub fn prune_backups(pair_id: &str, now: i64) {
    let limit = util::iso_date(now - BACKUP_DAYS * 86400);
    let is_date = |n: &str| {
        n.len() == 10 && n.bytes().enumerate().all(|(i, b)| if i == 4 || i == 7 { b == b'-' } else { b.is_ascii_digit() })
    };
    for entry in std::fs::read_dir(backup_root(pair_id)).into_iter().flatten().flatten() {
        // ISO dates sort like text.
        if entry.file_name().to_str().is_some_and(|n| is_date(n) && n < limit.as_str()) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn contains_files(folder: &Path) -> bool {
    std::fs::read_dir(folder).into_iter().flatten().flatten().any(|e| match e.file_type() {
        Ok(t) if t.is_dir() => contains_files(&e.path()),
        Ok(t) => t.is_file(),
        Err(_) => false,
    })
}

/// Reason why this folder can't be synced, if any.
pub fn check_local_folder(local: &str, settings: &Settings) -> Option<String> {
    let path = match std::fs::canonicalize(local) {
        Ok(p) if p.is_dir() => p,
        _ => return Some("That folder doesn't exist.".into()),
    };
    // Resolve links in the parent only: the folder itself may be a dead mount.
    let resolve = |p: &Path| {
        let p = util::absolute(p);
        match (p.parent().and_then(|d| std::fs::canonicalize(d).ok()), p.file_name()) {
            (Some(dir), Some(name)) => dir.join(name),
            _ => p,
        }
    };
    if resolve(&util::home()).starts_with(&path) {
        return Some("Choose a folder inside your home folder, not the home folder itself.".into());
    }
    let overlaps = |other: &Path| {
        let other = resolve(other);
        path.starts_with(&other) || other.starts_with(&path)
    };
    if overlaps(Path::new(&settings.mountpoint)) {
        return Some("That folder overlaps the mounted Google Drive folder.".into());
    }
    if [paths::state_dir(), paths::data_dir(), paths::cache_dir(), paths::config_dir()].iter().any(|d| overlaps(d)) {
        return Some("That folder contains this app's own data.".into());
    }
    let pair = settings.pairs.iter().find(|p| overlaps(Path::new(&p.local)))?;
    Some(format!("That folder overlaps {}, which is already synced.", pair.local))
}

/// `computer_id` is empty for My Drive.
pub fn check_remote_folder(account: &str, computer_id: &str, remote_path: &str, settings: &Settings) -> Option<String> {
    let clean = |p: &str| p.split('/').filter(|x| !x.is_empty()).collect::<PathBuf>();
    let new = clean(remote_path);
    let pair = settings.pairs.iter().find(|p| {
        let old = clean(&p.remote_path);
        p.remote == account && p.computer_id == computer_id && (old.starts_with(&new) || new.starts_with(&old))
    })?;
    let label = pair.remote_label();
    Some(format!("That Drive folder overlaps “{}”, which is already synced.", label.trim_end_matches('/')))
}

/// Map a failed bisync run to a state and a message.
pub fn classify(log: &str) -> (State, String) {
    let low = log.to_lowercase();
    if let Some((_, after)) = low.split_once("too many deletes") {
        let head: String = after.chars().take(80).collect();
        let side = if head.contains("path2") { "in Google Drive" } else { "on this computer" };
        (State::MassDelete, format!("More than half of the files were deleted {side}. Nothing has been changed yet."))
    } else if low.contains("empty current path") {
        let side = if low.contains("empty current path2") { "Google Drive" } else { "local" };
        (State::EmptySide, format!("The {side} folder is suddenly empty. Sync stopped to protect your files."))
    } else if low.contains("must run --resync") || low.contains("empty prior path") {
        (State::NeedsMerge, "The sync history is unusable. Merge both sides to continue; no files are deleted.".into())
    } else {
        (State::Error, rclone::friendly_error(&rclone::clean_error(log)))
    }
}

// --- watching for local changes ---------------------------------------------

/// Files that are never synced. Keep in step with `rclone::SYNC_EXCLUDES`.
fn is_ignored(path: &Path) -> bool {
    let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
    name.ends_with(".partial")
        || (name.starts_with(".~lock.") && name.ends_with('#'))
        || name.starts_with("~$")
        || name == ".directory"
        || path.iter().any(|c| c.to_str().is_some_and(|c| c.starts_with(".Trash-")))
}

fn is_change(kind: &EventKind) -> bool {
    match kind {
        EventKind::Access(access) => *access == AccessKind::Close(AccessMode::Write),
        EventKind::Modify(ModifyKind::Name(_)) | EventKind::Create(_) | EventKind::Remove(_) => true,
        _ => false,
    }
}

type WatchSlot = Arc<Mutex<Option<notify::RecommendedWatcher>>>;

/// Start watching on a thread of its own, since walking a big tree takes a while.
fn watch(pair: &SyncPair, tx: &Sender<Cmd>, slot: &WatchSlot) {
    let (id, root, tx, slot) = (pair.id.clone(), PathBuf::from(&pair.local), tx.clone(), slot.clone());
    std::thread::spawn(move || {
        let handler = move |event: notify::Result<notify::Event>| {
            let changed = match event {
                // Overflow: events were lost, so assume something changed.
                Ok(e) => e.need_rescan() || (is_change(&e.kind) && e.paths.iter().any(|p| !is_ignored(p))),
                Err(_) => false,
            };
            if changed {
                let _ = tx.send(Cmd::Touched(id.clone()));
            }
        };
        let config = notify::Config::default().with_follow_symlinks(false);
        let started = notify::RecommendedWatcher::new(handler, config).map(|mut w| {
            // On failure (e.g. too many folders) the periodic sync still covers everything.
            if let Err(e) = w.watch(&root, RecursiveMode::Recursive) {
                log::warn!("{} is not fully watched: {e}", root.display());
            }
            w
        });
        match started {
            Ok(w) => *lock(&slot) = Some(w),
            Err(e) => log::warn!("file watching unavailable: {e}"),
        }
    });
}

// --- manager ----------------------------------------------------------------

/// What the UI shows about a folder.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FolderView {
    pub pair: SyncPair,
    pub state: State,
    pub message: String,
    /// Completed runs, successful or not
    pub runs: u32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Request {
    pub manual: bool,
    pub force: bool,
    pub resync: bool,
}

enum Cmd {
    Reload,
    SyncAll(bool),
    Sync(String, Request),
    Touched(String),
    Pause(bool),
    Remove(String),
    Stop(Sender<()>),
}

#[derive(Clone)]
pub struct SyncManager {
    tx: Sender<Cmd>,
    views: Arc<Mutex<Vec<FolderView>>>,
}

impl SyncManager {
    pub fn new(settings: Shared, sink: Sink) -> Self {
        let (tx, rx) = channel();
        let views = Arc::new(Mutex::new(Vec::new()));
        let worker = Worker {
            settings, sink, rx,
            tx: tx.clone(),
            views: views.clone(),
            folders: Vec::new(),
            queue: Vec::new(),
            active: None,
            next_round: Instant::now(),
        };
        std::thread::spawn(move || worker.run());
        Self { tx, views }
    }

    fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    pub fn views(&self) -> Vec<FolderView> {
        lock(&self.views).clone()
    }

    /// Match running folders to the settings (after account, folder or interval changes).
    pub fn reload(&self) {
        self.send(Cmd::Reload);
    }

    pub fn sync_all(&self, manual: bool) {
        self.send(Cmd::SyncAll(manual));
    }

    pub fn request(&self, id: &str, request: Request) {
        self.send(Cmd::Sync(id.into(), request));
    }

    /// Something changed in a folder, on either side: sync it once things settle.
    pub fn touched(&self, id: &str) {
        self.send(Cmd::Touched(id.into()));
    }

    pub fn set_paused(&self, paused: bool) {
        self.send(Cmd::Pause(paused));
    }

    /// Stop syncing a folder. Files stay on both sides.
    pub fn remove(&self, id: &str) {
        self.send(Cmd::Remove(id.into()));
    }

    /// Stop everything and wait until that is done.
    pub fn stop(&self) {
        let (done, wait) = channel();
        self.send(Cmd::Stop(done));
        let _ = wait.recv();
    }
}

struct Folder {
    view: FolderView,
    force: bool,
    resync: bool,
    /// Changed while syncing, possibly by our own writes; one extra pass settles it.
    dirty: bool,
    settle_at: Option<Instant>,
    watcher: WatchSlot,
}

struct Active {
    id: String,
    /// Arguments of the actual sync, while the Drive folder is still being created
    next: Option<Vec<String>>,
    child: Child,
    lines: Receiver<String>,
    errors: Vec<String>,
}

struct Worker {
    settings: Shared,
    sink: Sink,
    rx: Receiver<Cmd>,
    tx: Sender<Cmd>,
    views: Arc<Mutex<Vec<FolderView>>>,
    folders: Vec<Folder>,
    queue: Vec<String>,
    active: Option<Active>,
    next_round: Instant,
}

impl Worker {
    fn run(mut self) {
        loop {
            match self.rx.recv_timeout(self.nap()) {
                Ok(Cmd::Stop(done)) => {
                    self.queue.clear();
                    self.cancel_active();
                    self.folders.clear();
                    let _ = done.send(());
                    return;
                }
                Ok(cmd) => self.handle(cmd),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return self.cancel_active(),
            }
            self.step();
            self.publish();
        }
    }

    fn nap(&self) -> Duration {
        if self.active.is_some() {
            return Duration::from_millis(100);
        }
        let due = self.folders.iter().filter_map(|f| f.settle_at).chain([self.next_round]).min();
        due.unwrap_or(self.next_round).saturating_duration_since(Instant::now())
    }

    fn publish(&self) {
        let now: Vec<_> = self.folders.iter().map(|f| f.view.clone()).collect();
        let changed = {
            let mut views = lock(&self.views);
            let changed = *views != now;
            *views = now;
            changed
        };
        if changed {
            (self.sink)(Event::SyncChanged);
        }
    }

    fn folder(&mut self, id: &str) -> Option<&mut Folder> {
        self.folders.iter_mut().find(|f| f.view.pair.id == id)
    }

    fn schedule(&mut self) {
        let minutes = lock(&self.settings).sync_interval_min.max(1);
        self.next_round = Instant::now() + Duration::from_secs(minutes * 60);
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Reload => self.reload(),
            Cmd::SyncAll(manual) => self.request_all(manual),
            Cmd::Sync(id, request) => self.request(&id, request),
            Cmd::Touched(id) => {
                if let Some(f) = self.folder(&id) {
                    match f.view.state {
                        State::Syncing => f.dirty = true,
                        State::Idle => f.settle_at = Some(Instant::now() + SETTLE),
                        _ => {} // after errors, wait for the regular interval
                    }
                }
            }
            Cmd::Pause(paused) => {
                settings::update(&self.settings, |s| s.sync_paused = paused);
                if paused {
                    for id in std::mem::take(&mut self.queue) {
                        if let Some(f) = self.folder(&id) {
                            f.view.state = State::Idle;
                            f.view.message.clear();
                        }
                    }
                    self.cancel_active();
                } else {
                    self.request_all(false);
                }
                (self.sink)(Event::SyncChanged);
            }
            Cmd::Remove(id) => {
                self.drop_folder(&id);
                settings::update(&self.settings, |s| s.pairs.retain(|p| p.id != id));
                let _ = std::fs::remove_dir_all(paths::state_dir().join("sync").join(&id));
            }
            Cmd::Stop(_) => unreachable!("handled by run"),
        }
    }

    fn reload(&mut self) {
        let wanted: Vec<SyncPair> = {
            let s = lock(&self.settings);
            s.pairs.iter().filter(|p| p.remote == s.account).cloned().collect()
        };
        let stale: Vec<String> = self.folders.iter().map(|f| f.view.pair.id.clone())
            .filter(|id| !wanted.iter().any(|p| p.id == *id)).collect();
        for id in stale {
            self.drop_folder(&id);
        }
        for pair in wanted {
            if self.folder(&pair.id).is_none() {
                let watcher = WatchSlot::default();
                watch(&pair, &self.tx, &watcher);
                self.folders.push(Folder {
                    view: FolderView { pair, ..Default::default() },
                    force: false, resync: false, dirty: false, settle_at: None, watcher,
                });
            }
        }
        self.schedule();
    }

    fn drop_folder(&mut self, id: &str) {
        self.queue.retain(|q| q != id);
        if self.active.as_ref().is_some_and(|a| a.id == id) {
            self.cancel_active();
        }
        self.folders.retain(|f| f.view.pair.id != id);
    }

    fn request_all(&mut self, manual: bool) {
        let ids: Vec<_> = self.folders.iter().map(|f| f.view.pair.id.clone()).collect();
        for id in ids {
            self.request(&id, Request { manual, ..Default::default() });
        }
    }

    fn request(&mut self, id: &str, r: Request) {
        let decided = r.force || r.resync;
        if lock(&self.settings).sync_paused && !(r.manual || decided) {
            return;
        }
        let Some(f) = self.folder(id) else { return };
        if f.view.state.needs_attention() && !decided {
            return;
        }
        if matches!(f.view.state, State::Syncing) {
            return;
        }
        f.force |= r.force;
        f.resync |= r.resync;
        f.settle_at = None;
        if f.view.state != State::Queued {
            f.view.state = State::Queued;
            f.view.message = "Waiting…".into();
            self.queue.push(id.into());
        }
    }

    fn step(&mut self) {
        let now = Instant::now();
        if now >= self.next_round {
            self.schedule();
            self.request_all(false);
        }
        let settled: Vec<_> = self.folders.iter_mut()
            .filter(|f| f.settle_at.is_some_and(|t| now >= t))
            .map(|f| { f.settle_at = None; f.view.pair.id.clone() }).collect();
        for id in settled {
            self.request(&id, Request::default());
        }
        if let Some(active) = &mut self.active {
            let exited = active.child.try_wait().ok().flatten();
            self.read_log(exited.is_some());
            if let Some(status) = exited {
                self.finish(status.success());
            }
        }
        while self.active.is_none() && !self.queue.is_empty() {
            let id = self.queue.remove(0);
            self.begin(&id);
        }
    }

    fn begin(&mut self, id: &str) {
        let bwlimit = lock(&self.settings).bwlimit();
        let tx = self.tx.clone();
        let Some(f) = self.folder(id) else { return };
        let (force, resync) = (std::mem::take(&mut f.force), std::mem::take(&mut f.resync));
        f.dirty = false;
        let pair = &f.view.pair;
        let local = Path::new(&pair.local);
        // Never recreate a missing folder: it may be on a disk that isn't mounted, and an
        // empty stand-in would look as if every file had been deleted.
        if !local.is_dir() {
            f.view.state = State::Error;
            f.view.message = format!("{} is missing.", pair.local);
            f.view.runs += 1;
            *lock(&f.watcher) = None; // watch anew once it is back
            return;
        }
        if lock(&f.watcher).is_none() {
            watch(pair, &tx, &f.watcher);
        }
        let now = util::unix_now() as i64;
        prune_backups(id, now);
        let backup = backup_root(id).join(util::iso_date(now));
        let args = rclone::bisync_args(pair, &bwlimit, &backup, resync || !pair.initialized, force);
        // The Drive folder may be new. Later on it must not be created here: a folder that
        // vanished has to stop the sync, not look empty.
        let (first, next) = if pair.initialized {
            (args, None)
        } else {
            (rclone::mkdir_args(pair), Some(args))
        };
        match std::fs::create_dir_all(paths::state_dir().join("sync").join(id)) {
            Ok(()) => self.spawn(id, first, next),
            Err(e) => self.spawn_failed(id, &e),
        }
    }

    fn spawn_failed(&mut self, id: &str, error: &std::io::Error) {
        if let Some(f) = self.folder(id) {
            f.view.state = State::Error;
            f.view.message = format!("Can't start rclone: {error}");
            f.view.runs += 1;
        }
    }

    fn spawn(&mut self, id: &str, args: Vec<String>, next: Option<Vec<String>>) {
        match rclone::command().args(args).stderr(Stdio::piped()).spawn() {
            Ok(mut child) => {
                if let Some(f) = self.folder(id) {
                    f.view.state = State::Syncing;
                    f.view.message = "Syncing…".into();
                }
                let (line_tx, lines) = channel();
                if let Some(stderr) = child.stderr.take() {
                    std::thread::spawn(move || {
                        for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
                            if line_tx.send(String::from_utf8_lossy(&line).into_owned()).is_err() {
                                break;
                            }
                        }
                    });
                }
                self.active = Some(Active { id: id.into(), next, child, lines, errors: Vec::new() });
            }
            Err(e) => self.spawn_failed(id, &e),
        }
    }

    /// Digest log lines; with `to_end`, until the reader thread is through.
    fn read_log(&mut self, to_end: bool) {
        let Some(active) = &mut self.active else { return };
        let folder = self.folders.iter().find(|f| f.view.pair.id == active.id)
            .map(|f| util::file_name(&f.view.pair.local)).unwrap_or_default();
        let mut items = Vec::new();
        let lines: Vec<String> = if to_end { active.lines.iter().collect() } else { active.lines.try_iter().collect() };
        for line in lines {
            let Ok(entry) = serde_json::from_str::<Value>(&line) else {
                active.errors.push(line);
                continue;
            };
            let text = |key: &str| entry[key].as_str().unwrap_or_default();
            let (msg, name) = (text("msg"), text("object"));
            if matches!(text("level"), "error" | "critical" | "notice" | "warning") {
                log::info!("bisync {}: {name} {}", active.id, msg.trim());
                active.errors.push(msg.into());
            }
            let action = if msg.starts_with("Copied") {
                "Synced"
            } else if msg == "Deleted" || msg.starts_with("Moved into backup dir") {
                "Removed"
            } else {
                continue;
            };
            if !name.is_empty() {
                items.push(Activity {
                    action, name: format!("{folder}/{name}"),
                    size: entry["size"].as_i64().unwrap_or(0), error: String::new(),
                });
            }
        }
        if !items.is_empty() {
            (self.sink)(Event::Activity(items));
        }
    }

    fn finish(&mut self, success: bool) {
        let Some(mut active) = self.active.take() else { return };
        if let (true, Some(args)) = (success, active.next.take()) {
            return self.spawn(&active.id, args, None);
        }
        let Some(f) = self.folder(&active.id) else { return };
        f.view.runs += 1;
        if success {
            // An empty listing can't serve as a baseline, so keep merging until there is
            // at least one file.
            f.view.pair.initialized = contains_files(Path::new(&f.view.pair.local));
            f.view.pair.last_success = util::unix_now();
            f.view.state = State::Idle;
            f.view.message.clear();
            if f.dirty {
                f.settle_at = Some(Instant::now() + SETTLE);
            }
            let pair = f.view.pair.clone();
            settings::update(&self.settings, |s| {
                if let Some(p) = s.pairs.iter_mut().find(|p| p.id == pair.id) {
                    *p = pair;
                }
            });
        } else {
            (f.view.state, f.view.message) = classify(&active.errors.join("\n"));
            if f.view.state.needs_attention() {
                let event = Event::Attention {
                    folder: util::file_name(&f.view.pair.local), message: f.view.message.clone(),
                };
                (self.sink)(event);
            }
        }
    }

    fn cancel_active(&mut self) {
        let Some(mut active) = self.active.take() else { return };
        util::stop_child(&mut active.child, Duration::from_secs(8));
        if let Some(f) = self.folder(&active.id) {
            f.view.state = State::Idle;
            f.view.message.clear();
        }
    }
}
