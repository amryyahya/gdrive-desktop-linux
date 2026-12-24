//! GDrive Desktop - an unofficial Google Drive client for Linux, built on rclone.

pub mod app;
pub mod changes;
pub mod google;
pub mod icons;
pub mod ipc;
pub mod mount;
pub mod paths;
pub mod rclone;
pub mod settings;
pub mod signin;
pub mod sync;
pub mod thumbs;
pub mod tray;
pub mod ui;
pub mod util;

use std::sync::Arc;

pub const APP_ID: &str = "gdrive-desktop";
pub const APP_NAME: &str = "GDrive Desktop";

#[derive(Clone, Debug, PartialEq)]
pub struct Activity {
    pub action: &'static str,
    pub name: String,
    pub size: i64,
    pub error: String,
}

/// Sent by the engine threads to whoever drives them (the UI, or a test).
#[derive(Clone, Debug)]
pub enum Event {
    MountChanged,
    /// Path relative to the mount
    FolderOpened(String),
    SyncChanged,
    Activity(Vec<Activity>),
    /// Human-readable lines about running and queued transfers; empty when idle.
    Transfers(Vec<String>),
    Attention { folder: String, message: String },
}

pub type Sink = Arc<dyn Fn(Event) + Send + Sync>;
