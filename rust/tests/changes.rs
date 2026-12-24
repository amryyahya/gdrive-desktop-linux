//! Changes in Drive reach synced folders quickly: real syncs, and a stand-in for Google's API.
mod common;

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{recorder, shared, wait, write, Env};
use gdrive_desktop::changes::ChangeWatcher;
use gdrive_desktop::settings::{Shared, SyncPair};
use gdrive_desktop::sync::{State, SyncManager};
use serde_json::{json, Value};

#[derive(Default)]
struct Drive {
    changes: Vec<Value>,
    parents: HashMap<&'static str, &'static str>,
    requests: Vec<String>,
    /// Answer requests for changes with this status
    refuse: Option<u16>,
}

fn serve(drive: Arc<Mutex<Drive>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut header = String::new();
            while reader.read_line(&mut header).unwrap_or(0) > 2 {
                header.clear();
            }
            let path = line.split(' ').nth(1).unwrap_or_default().to_string();
            let mut d = drive.lock().unwrap();
            d.requests.push(path.clone());
            let (mut status, mut body) = (200, Value::Null);
            if path.starts_with("/changes/startPageToken") {
                body = json!({ "startPageToken": d.changes.len().to_string() });
            } else if let Some(code) = d.refuse.filter(|_| path.starts_with("/changes?")) {
                status = code;
            } else if let Some((_, rest)) = path.split_once("pageToken=") {
                // One change per page
                let at: usize = rest.split('&').next().unwrap().parse().unwrap();
                body = match d.changes.get(at) {
                    Some(change) if at + 1 < d.changes.len() => json!({ "changes": [change], "nextPageToken": (at + 1).to_string() }),
                    Some(change) => json!({ "changes": [change], "newStartPageToken": (at + 1).to_string() }),
                    None => json!({ "changes": [], "newStartPageToken": at.to_string() }),
                };
            } else if let Some(id) = path.strip_prefix("/files/").and_then(|p| p.split('?').next()) {
                match d.parents.get(id) {
                    Some(parent) => body = json!({ "parents": [parent] }),
                    None => status = 404,
                }
            }
            drop(d);
            let body = body.to_string();
            let _ = write!(reader.into_inner(), "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    base
}

struct Fixture {
    env: Env,
    sync: SyncManager,
    drive: Arc<Mutex<Drive>>,
    settings: Shared,
    _watcher: ChangeWatcher,
}

impl Fixture {
    /// One folder in sync with the computer "PC", settled and being watched
    fn new() -> Self {
        let env = Env::new();
        let conf = env.home.join("rclone.conf");
        write(&conf, &format!("{}token = {{\"access_token\":\"t0ken\"}}\n", common::read(&conf)));
        let local = env.home.join("Docs");
        std::fs::create_dir(&local).unwrap();
        write(env.cloud.join("first"), "1");
        let mut s = env.settings();
        s.pairs.push(SyncPair { computer_id: "PC".into(), ..SyncPair::new(local.to_str().unwrap(), "fake", "") });
        let settings = shared(s);
        let sync = SyncManager::new(settings.clone(), recorder().0);
        sync.reload();
        sync.sync_all(false);
        wait("first sync", || local.join("first").exists() && sync.views()[0].pair.initialized);
        let drive = Arc::new(Mutex::new(Drive { parents: HashMap::from([("sub", "PC"), ("other", "elsewhere")]), ..Default::default() }));
        let base = serve(drive.clone());
        let watcher = ChangeWatcher::with_api(settings.clone(), sync.clone(), &base, Duration::from_millis(200));
        let f = Self { env, sync, drive, settings, _watcher: watcher };
        wait("watching", || f.polls() > 1);
        f.settle();
        f
    }

    fn polls(&self) -> usize {
        self.drive.lock().unwrap().requests.iter().filter(|r| r.starts_with("/changes?")).count()
    }

    fn runs(&self) -> u32 {
        self.sync.views()[0].runs
    }

    /// Longer than the quiet time before a sync
    fn settle(&self) {
        std::thread::sleep(Duration::from_millis(3800));
        wait("idle", || self.sync.views()[0].state == State::Idle);
    }

    fn change(&self, id: &str, parent: &str) {
        self.drive.lock().unwrap().changes.push(json!({ "changeType": "file", "fileId": id, "removed": false, "file": { "parents": [parent] } }));
    }
}

#[test]
fn drive_changes_sync_soon() {
    let f = Fixture::new();
    let before = f.runs();
    write(f.env.cloud.join("new"), "from the phone");
    f.change("x", "other"); // on another page, and not ours
    f.change("new", "sub"); // two levels down
    wait("the new file", || f.env.home.join("Docs/new").exists());
    // The download touched the local folder, which causes one more pass, and then it rests.
    f.settle();
    let after = f.runs();
    assert!(after <= before + 2, "{before} -> {after}");
    f.settle();
    assert_eq!(f.runs(), after, "keeps syncing");

    // Gone for good: could have been anywhere
    f.drive.lock().unwrap().changes.push(json!({ "changeType": "file", "fileId": "y", "removed": true }));
    wait("sync after a removal", || f.runs() == after + 1);
}

#[test]
fn drive_changes_elsewhere_are_ignored() {
    let f = Fixture::new();
    let before = f.runs();
    f.change("x", "other");
    f.change("y", "other");
    f.settle();
    assert_eq!(f.runs(), before);
    let seen = f.drive.lock().unwrap().requests.iter().filter(|r| r.starts_with("/files/other")).count();
    assert_eq!(seen, 1, "folders are looked up once");

    // A folder moved in: what was known about it no longer holds
    f.change("other", "PC");
    f.change("z", "other");
    wait("sync after the move", || f.runs() > before);
}

#[test]
fn drive_changes_survive_errors_and_pausing() {
    let f = Fixture::new();
    let before = f.runs();
    // Changes made while Google can't be asked aren't lost
    f.drive.lock().unwrap().refuse = Some(503);
    f.change("a", "PC");
    std::thread::sleep(Duration::from_millis(500));
    f.drive.lock().unwrap().refuse = None;
    wait("sync after an outage", || f.runs() > before);
    f.settle();

    let (before, polls) = (f.runs(), f.polls());
    f.sync.set_paused(true);
    wait("pause", || f.settings.lock().unwrap().sync_paused);
    std::thread::sleep(Duration::from_millis(500));
    let paused_at = f.polls();
    assert!(paused_at <= polls + 5);
    f.change("b", "PC");
    f.settle();
    assert_eq!((f.polls(), f.runs()), (paused_at, before), "nothing is asked or synced while paused");
}
