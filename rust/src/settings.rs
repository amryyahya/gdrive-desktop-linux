//! User settings, in the same JSON file as the Python version. Credentials are not kept
//! here: rclone owns those.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::{paths, util};

/// A local folder kept in two-way sync with a folder in My Drive or in one of the "Computers".
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncPair {
    pub local: String,
    /// rclone remote (account) name
    pub remote: String,
    /// Path inside My Drive or the computer, "" for the root
    pub remote_path: String,
    /// Folder ID and name of the computer; both empty for My Drive
    pub computer_id: String,
    pub computer_name: String,
    pub id: String,
    /// False until a first sync with content succeeded. Until then every run is a
    /// "resync" (a merge which never deletes anything).
    pub initialized: bool,
    pub last_success: f64,
}

impl SyncPair {
    pub fn new(local: &str, remote: &str, remote_path: &str) -> Self {
        let mut bytes = [0u8; 6];
        File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)).expect("/dev/urandom is readable");
        Self {
            local: local.into(),
            remote: remote.into(),
            remote_path: remote_path.into(),
            id: bytes.iter().map(|b| format!("{b:02x}")).collect(),
            ..Self::default()
        }
    }

    /// rclone target of the synced Drive folder
    pub fn target(&self) -> String {
        format!("{}:{}", crate::rclone::root(&self.remote, &self.computer_id), self.remote_path)
    }

    /// The Drive folder as shown to the user
    pub fn remote_label(&self) -> String {
        let place = if self.computer_id.is_empty() { crate::rclone::MY_DRIVE } else { &self.computer_name };
        format!("{place}/{}", self.remote_path)
    }
}

/// A computer from Drive's "Computers" section. Google offers no way to list these, so the
/// user adds them by link.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Computer {
    /// rclone remote (account) name
    pub remote: String,
    pub name: String,
    pub folder_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub account: String,
    pub account_created_by_app: bool,
    pub mountpoint: String,
    pub show_shared_with_me: bool,
    pub show_shared_drives: bool,
    pub cache_size_gb: u32,
    /// MiB/s, 0 = unlimited
    pub upload_limit_mb: f64,
    pub download_limit_mb: f64,
    pub sync_interval_min: u64,
    pub sync_paused: bool,
    pub notifications: bool,
    pub thumbnails: bool,
    /// Label shown in the mount -> rclone remote string, as last mounted
    pub upstreams: BTreeMap<String, String>,
    pub pairs: Vec<SyncPair>,
    pub computers: Vec<Computer>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            account: String::new(),
            account_created_by_app: false,
            mountpoint: util::home().join("GoogleDrive").to_string_lossy().into_owned(),
            show_shared_with_me: true,
            show_shared_drives: true,
            cache_size_gb: 10,
            upload_limit_mb: 0.0,
            download_limit_mb: 0.0,
            sync_interval_min: 5,
            sync_paused: false,
            notifications: true,
            thumbnails: true,
            upstreams: BTreeMap::new(),
            pairs: Vec::new(),
            computers: Vec::new(),
        }
    }
}

impl Settings {
    pub fn file() -> PathBuf {
        paths::config_dir().join("settings.json")
    }

    pub fn load() -> Self {
        let file = Self::file();
        let Ok(text) = fs::read(&file) else { return Self::default() };
        serde_json::from_slice(&text).unwrap_or_else(|e| {
            log::error!("unreadable settings: {e}");
            // Keep the file for inspection rather than overwriting it.
            let _ = fs::rename(&file, file.with_extension("json.broken"));
            Self::default()
        })
    }

    pub fn save(&self) {
        let write = || -> anyhow::Result<()> {
            fs::create_dir_all(paths::config_dir())?;
            let tmp = Self::file().with_extension("tmp");
            let mut out = File::create(&tmp)?;
            out.write_all(&serde_json::to_vec_pretty(self)?)?;
            out.sync_all()?;
            fs::rename(tmp, Self::file())?;
            Ok(())
        };
        if let Err(e) = write() {
            log::error!("saving settings: {e}");
        }
    }

    /// (folder ID, name) of the computers added for the current account
    pub fn account_computers(&self) -> Vec<(String, String)> {
        let own = self.computers.iter().filter(|c| c.remote == self.account);
        own.map(|c| (c.folder_id.clone(), c.name.clone())).collect()
    }

    pub fn bwlimit(&self) -> String {
        let one = |v: f64| if v > 0.0 { format!("{}Ki", ((v * 1024.0) as u64).max(1)) } else { "off".into() };
        match (one(self.upload_limit_mb), one(self.download_limit_mb)) {
            (up, down) if up == "off" && down == "off" => up,
            (up, down) => format!("{up}:{down}"),
        }
    }
}

pub type Shared = Arc<Mutex<Settings>>;

/// Change the shared settings and write them to disk.
pub fn update<R>(shared: &Shared, change: impl FnOnce(&mut Settings) -> R) -> R {
    let mut settings = util::lock(shared);
    let result = change(&mut settings);
    settings.save();
    result
}
