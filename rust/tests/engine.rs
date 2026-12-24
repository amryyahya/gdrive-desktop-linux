//! End-to-end tests against the real rclone binary and real FUSE mounts.
mod common;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{names, read, recorder, shared, wait, write, Env};
use gdrive_desktop::mount::{mount_entry, MountManager, Phase};
use gdrive_desktop::settings::{Settings, Shared, SyncPair};
use gdrive_desktop::signin::{Details, Progress, SignIn};
use gdrive_desktop::sync::{backup_root, FolderView, Request, State, SyncManager};
use gdrive_desktop::{rclone, Activity, Event};

// --- mount ---

struct Mount {
    manager: MountManager,
    settings: Shared,
    events: Arc<Mutex<Vec<Event>>>,
    env: Env,
}

impl Mount {
    fn new() -> Self {
        let env = Env::new();
        write(env.cloud.join("hello.txt"), "hello");
        let settings = shared(env.settings());
        let (sink, events) = recorder();
        Self { manager: MountManager::new(settings.clone(), sink), settings, events, env }
    }

    #[track_caller]
    fn up(&self, manager: &MountManager) {
        manager.start();
        wait("mount", || matches!(manager.status().phase, Phase::Mounted | Phase::Error));
        assert_eq!(manager.status().phase, Phase::Mounted, "{}", manager.status().message);
    }

    fn uploads(&self) -> Vec<Activity> {
        let events = self.events.lock().unwrap();
        events.iter().filter_map(|e| if let Event::Activity(a) = e { Some(a.clone()) } else { None })
            .flatten().filter(|a| a.action == "Uploaded").collect()
    }

    fn point(&self) -> String {
        self.settings.lock().unwrap().mountpoint.clone()
    }
}

#[test]
fn mount_reads_writes_and_reports() {
    let m = Mount::new();
    m.up(&m.manager);
    assert_eq!(read(m.env.drive().join("hello.txt")), "hello");
    write(m.env.drive().join("new.txt"), "data");
    wait("queued upload", || m.manager.status().pending_uploads == 1);
    wait("upload", || !m.uploads().is_empty());
    assert_eq!(read(m.env.cloud.join("new.txt")), "data");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(m.uploads().iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["My Drive/new.txt"]);
    m.manager.stop();
    assert!(mount_entry(&m.point()).is_none());
    assert_eq!(m.manager.status().phase, Phase::Stopped);
}

#[test]
fn mount_unsent_upload_survives_quit() {
    let m = Mount::new();
    m.up(&m.manager);
    write(m.env.drive().join("late.txt"), "late");
    m.manager.stop();
    assert!(!m.env.cloud.join("late.txt").exists());
    // A changed mount layout must not orphan the cached upload.
    m.settings.lock().unwrap().show_shared_with_me = true;
    m.up(&m.manager);
    assert_eq!(names(&m.env.home.join("GoogleDrive")), ["My Drive", "Shared with me"]);
    wait("resumed upload", || m.env.cloud.join("late.txt").exists());
    m.manager.stop();
}

#[test]
fn mount_recovers_when_rclone_dies() {
    let m = Mount::new();
    m.up(&m.manager);
    let pid = m.manager.status().pid.unwrap();
    std::process::Command::new("kill").args(["-9", &pid.to_string()]).status().unwrap();
    wait("crash detection", || m.manager.status().phase == Phase::Error);
    wait("remount", || m.manager.status().phase == Phase::Mounted);
    assert_eq!(read(m.env.drive().join("hello.txt")), "hello");
    m.manager.stop();
}

#[test]
fn mount_takes_over_after_app_crash() {
    let m = Mount::new();
    // What a crash leaves behind: rclone still running, with nobody looking after it.
    std::fs::create_dir(m.point()).unwrap();
    rclone::save_mount_remote("fake", &rclone::build_upstreams("fake", false, &[], &[])).unwrap();
    let mut orphan = rclone::command().args(rclone::mount_args(&m.settings.lock().unwrap())).spawn().unwrap();
    wait("orphaned mount", || mount_entry(&m.point()).is_some());
    m.up(&m.manager);
    assert!(orphan.try_wait().unwrap().is_some(), "the orphan was shut down");
    assert_eq!(read(m.env.drive().join("hello.txt")), "hello");
    m.manager.stop();
    assert!(mount_entry(&m.point()).is_none());
}

#[test]
fn mount_stops_with_open_file() {
    let m = Mount::new();
    m.up(&m.manager);
    let _open = std::fs::File::open(m.env.drive().join("hello.txt")).unwrap();
    m.manager.stop();
    assert!(mount_entry(&m.point()).is_none());
}

#[test]
fn mount_refuses_non_empty_folder() {
    let m = Mount::new();
    let dir = PathBuf::from(m.point());
    std::fs::create_dir(&dir).unwrap();
    write(dir.join("mine"), "x");
    m.manager.start();
    wait("error", || m.manager.status().phase == Phase::Error);
    assert!(m.manager.status().message.contains("not empty"));
    assert_eq!(read(dir.join("mine")), "x");
    m.manager.stop();
}

#[test]
fn mount_moves_to_new_location() {
    let m = Mount::new();
    m.up(&m.manager);
    let old = m.point();
    let new = m.env.home.join("Elsewhere").to_string_lossy().into_owned();
    m.settings.lock().unwrap().mountpoint = new.clone();
    m.manager.restart();
    wait("new mount", || mount_entry(&new).is_some());
    assert!(mount_entry(&old).is_none());
    m.manager.stop();
}

// --- sync ---

struct Sync {
    manager: SyncManager,
    id: String,
    local: PathBuf,
    remote: PathBuf,
    env: Env,
}

impl Drop for Sync {
    fn drop(&mut self) {
        self.manager.stop();
    }
}

impl Sync {
    fn new(with_files: bool) -> Self {
        let env = Env::new();
        let (local, remote) = (env.home.join("Docs"), env.cloud.join("docs"));
        std::fs::create_dir(&local).unwrap();
        std::fs::create_dir(&remote).unwrap();
        if with_files {
            for i in 0..4 {
                write(local.join(format!("l{i}")), &format!("local {i}"));
            }
            write(remote.join("r"), "remote");
        }
        let mut s = env.settings();
        s.pairs.push(SyncPair::new(local.to_str().unwrap(), "fake", "docs"));
        s.save();
        let id = s.pairs[0].id.clone();
        let manager = SyncManager::new(shared(s), recorder().0);
        manager.reload();
        wait("folder", || !manager.views().is_empty());
        Self { manager, id, local, remote, env }
    }

    fn view(&self) -> FolderView {
        self.manager.views().remove(0)
    }

    #[track_caller]
    fn run(&self, request: Request) -> FolderView {
        wait("idle", || !matches!(self.view().state, State::Queued | State::Syncing));
        let before = self.view().runs;
        self.manager.request(&self.id, Request { manual: true, ..request });
        wait("sync", || self.view().runs > before);
        self.view()
    }

    #[track_caller]
    fn sync(&self) -> FolderView {
        self.run(Request::default())
    }

    #[track_caller]
    fn mass_delete(&self) {
        assert_eq!(self.sync().state, State::Idle, "{}", self.view().message);
        for name in ["l0", "l1", "l2", "r"] {
            std::fs::remove_file(self.remote.join(name)).unwrap();
        }
        let view = self.sync();
        assert_eq!(view.state, State::MassDelete, "{}", view.message);
        assert!(view.message.contains("in Google Drive"));
        assert_eq!(names(&self.local).len(), 5);
        self.manager.sync_all(true); // must not run by itself
        std::thread::sleep(Duration::from_millis(700));
        assert_eq!(self.view(), view);
    }
}

#[test]
fn sync_merges_then_propagates() {
    let s = Sync::new(true);
    let view = s.sync();
    assert_eq!(view.state, State::Idle, "{}", view.message);
    assert!(view.pair.initialized && Settings::load().pairs[0].initialized);
    assert_eq!(names(&s.local), names(&s.remote));
    assert_eq!(names(&s.local).len(), 5);
    std::fs::remove_file(s.remote.join("l0")).unwrap();
    write(s.local.join("l1"), "edited locally");
    s.sync();
    assert!(!s.local.join("l0").exists());
    assert_eq!(read(s.remote.join("l1")), "edited locally");
    let day = std::fs::read_dir(backup_root(&s.id)).unwrap().next().unwrap().unwrap().path();
    assert_eq!(read(day.join("l0")), "local 0");
}

#[test]
fn sync_keeps_both_versions_of_a_conflict() {
    let s = Sync::new(true);
    s.sync();
    write(s.local.join("l1"), "from here");
    std::thread::sleep(Duration::from_millis(1100));
    write(s.remote.join("l1"), "from the cloud");
    s.sync();
    for side in [&s.local, &s.remote] {
        assert_eq!(read(side.join("l1")), "from the cloud");
        assert_eq!(read(side.join("l1.conflict1")), "from here");
    }
}

#[test]
fn sync_mass_delete_restore() {
    let s = Sync::new(true);
    s.mass_delete();
    s.run(Request { resync: true, ..Default::default() });
    assert_eq!(names(&s.remote).len(), 5);
}

#[test]
fn sync_mass_delete_confirm() {
    let s = Sync::new(true);
    s.mass_delete();
    s.run(Request { force: true, ..Default::default() });
    assert_eq!(names(&s.local), ["l3"]);
}

#[test]
fn sync_protects_against_an_emptied_side() {
    let s = Sync::new(true);
    s.sync();
    for name in names(&s.local) {
        std::fs::remove_file(s.local.join(name)).unwrap();
    }
    let view = s.sync();
    assert_eq!(view.state, State::EmptySide, "{}", view.message);
    assert_eq!(names(&s.remote).len(), 5);
}

#[test]
fn sync_does_not_recreate_a_missing_folder() {
    let s = Sync::new(true);
    s.sync();
    std::fs::rename(&s.local, s.env.home.join("gone")).unwrap();
    assert_eq!(s.sync().state, State::Error);
    assert!(!s.local.exists());
    assert_eq!(names(&s.remote).len(), 5);
}

#[test]
fn sync_starts_empty_then_gets_files() {
    let s = Sync::new(false);
    let view = s.sync();
    assert_eq!(view.state, State::Idle, "{}", view.message);
    assert!(!view.pair.initialized);
    write(s.remote.join("first"), "1");
    s.sync();
    assert_eq!(names(&s.local), ["first"]);
}

#[test]
fn sync_creates_a_new_drive_folder_but_only_at_first() {
    let s = Sync::new(true);
    std::fs::remove_dir_all(&s.remote).unwrap();
    let view = s.sync();
    assert_eq!(view.state, State::Idle, "{}", view.message);
    assert_eq!(names(&s.remote).len(), 4);
    std::fs::remove_dir_all(&s.remote).unwrap();
    let view = s.sync();
    assert_ne!(view.state, State::Idle, "a vanished folder stops the sync");
    assert_eq!(names(&s.local).len(), 4);
}

#[test]
fn sync_follows_local_changes() {
    let s = Sync::new(true);
    s.sync();
    std::thread::sleep(Duration::from_secs(4)); // the extra pass after our own writes
    wait("idle", || s.view().state == State::Idle);
    let deep = s.local.join("sub/deep");
    std::fs::create_dir_all(&deep).unwrap();
    write(deep.join("note"), "one");
    wait("new nested file", || s.remote.join("sub/deep/note").exists());
    std::thread::sleep(Duration::from_secs(4));
    use std::io::Write;
    // In-place write, in a folder created later
    std::fs::File::options().append(true).open(deep.join("note")).unwrap().write_all(b" two").unwrap();
    wait("in-place edit", || read(s.remote.join("sub/deep/note")) == "one two");
    std::thread::sleep(Duration::from_secs(5));
    let settled = s.view().runs;
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(s.view().runs, settled, "sync keeps triggering itself");
}

#[test]
fn sync_pause_and_remove() {
    let s = Sync::new(true);
    s.manager.set_paused(true);
    s.manager.sync_all(false);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!((s.view().state, s.view().runs), (State::Idle, 0));
    assert!(Settings::load().sync_paused);
    s.manager.remove(&s.id);
    wait("removal", || s.manager.views().is_empty() && Settings::load().pairs.is_empty());
    assert_eq!(names(&s.local).len(), 4);
}

// --- sign-in ---

/// A stand-in for the browser: rclone calls xdg-open, which only takes a note.
fn stub_browser(env: &Env) {
    use std::os::unix::fs::PermissionsExt;
    let bin = env.home.join("bin");
    std::fs::create_dir(&bin).unwrap();
    write(bin.join("xdg-open"), &format!("#!/bin/sh\necho \"$1\" >>'{}'\n", env.home.join("opened").display()));
    std::fs::set_permissions(bin.join("xdg-open"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()));
}

#[test]
fn signin_opens_browser_hides_secret_and_cancels() {
    let env = Env::new();
    stub_browser(&env);
    let seen: Arc<Mutex<Vec<Progress>>> = Arc::default();
    let sink = seen.clone();
    let details = Details { name: "acct".into(), client_id: "id".into(), client_secret: "s3cr3t".into(), renew: false };
    let signin = SignIn::start(details, move |p| sink.lock().unwrap().push(p)).unwrap();
    wait("link", || !seen.lock().unwrap().is_empty());
    wait("browser", || read(env.home.join("opened")).contains("/auth?state="));
    assert!(!read(format!("/proc/{}/cmdline", signin.pid())).contains("s3cr3t"));
    assert!(rclone::remote_names().unwrap().contains("acct"));
    drop(signin);
    assert!(!rclone::remote_names().unwrap().contains("acct"), "unfinished account is removed");
    assert!(!seen.lock().unwrap().iter().any(|p| matches!(p, Progress::Done(_))), "silent after cancelling");
}

#[test]
fn signin_never_touches_an_existing_account() {
    let _env = Env::new();
    let seen: Arc<Mutex<Vec<Progress>>> = Arc::default();
    let sink = seen.clone();
    let _signin = SignIn::start(Details { name: "fake".into(), ..Default::default() }, move |p| sink.lock().unwrap().push(p)).unwrap();
    wait("result", || !seen.lock().unwrap().is_empty());
    assert!(matches!(&seen.lock().unwrap()[0], Progress::Done(Err(e)) if e.contains("already exists")));
    assert!(rclone::remote_names().unwrap().contains("fake"));
}
