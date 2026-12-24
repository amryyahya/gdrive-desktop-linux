//! Isolated environment: own HOME, own rclone config, and a local folder posing as Drive.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use gdrive_desktop::settings::{Settings, Shared};
use gdrive_desktop::{mount, paths, Event, Sink};

pub struct Env {
    pub home: PathBuf,
    pub cloud: PathBuf,
    tmp: tempfile::TempDir,
    // The environment belongs to the whole process, so cases must take turns.
    _turn: MutexGuard<'static, ()>,
}

static TURN: Mutex<()> = Mutex::new(());

impl Env {
    pub fn new() -> Self {
        let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::Builder::new().prefix("gdd").tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        let cloud = home.join("cloud");
        std::fs::create_dir(&cloud).unwrap();
        std::fs::create_dir(home.join("run")).unwrap();
        std::fs::write(home.join("rclone.conf"), format!("[fake]\ntype = alias\nremote = {}\n", cloud.display())).unwrap();
        for (var, dir) in [
            ("HOME", ""), ("XDG_RUNTIME_DIR", "run"), ("RCLONE_CONFIG", "rclone.conf"),
            ("XDG_CONFIG_HOME", ".config"), ("XDG_CACHE_HOME", ".cache"),
            ("XDG_DATA_HOME", ".local/share"), ("XDG_STATE_HOME", ".local/state"),
        ] {
            std::env::set_var(var, home.join(dir));
        }
        std::env::set_var("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent"); // leave the real desktop alone
        paths::prepare_runtime_dir().unwrap();
        Self { home, cloud, tmp, _turn: turn }
    }

    pub fn settings(&self) -> Settings {
        Settings { account: "fake".into(), show_shared_with_me: false, show_shared_drives: false, ..Default::default() }
    }

    pub fn drive(&self) -> PathBuf {
        self.home.join("GoogleDrive/My Drive")
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        // Never let the temporary folder be deleted through a mount left by a failed test.
        for dir in ["GoogleDrive", "Elsewhere"] {
            let dir = self.home.join(dir).to_string_lossy().into_owned();
            if mount::mount_entry(&dir).is_some() {
                mount::unmount(&dir);
            }
        }
        let _ = self.tmp.path();
    }
}

pub fn shared(settings: Settings) -> Shared {
    Arc::new(Mutex::new(settings))
}

pub fn recorder() -> (Sink, Arc<Mutex<Vec<Event>>>) {
    let events: Arc<Mutex<Vec<Event>>> = Arc::default();
    let sink = events.clone();
    (Arc::new(move |e| sink.lock().unwrap().push(e)), events)
}

#[track_caller]
pub fn wait(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(25);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

pub fn write(path: impl AsRef<Path>, text: &str) {
    std::fs::write(path, text).unwrap();
}

pub fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> =
        std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}
