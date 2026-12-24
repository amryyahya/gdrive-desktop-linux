//! XDG locations, shared with the Python version of this app.

use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::PathBuf;

use crate::{util, APP_ID};

fn xdg(var: &str, default: &str) -> PathBuf {
    match std::env::var_os(var).map(PathBuf::from) {
        Some(p) if p.is_absolute() => p,
        _ => util::home().join(default),
    }
}

pub fn config_dir() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join(APP_ID)
}

/// Shared by all programs
pub fn user_cache_dir() -> PathBuf {
    xdg("XDG_CACHE_HOME", ".cache")
}

pub fn cache_dir() -> PathBuf {
    user_cache_dir().join(APP_ID)
}

pub fn state_dir() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state").join(APP_ID)
}

pub fn data_dir() -> PathBuf {
    xdg("XDG_DATA_HOME", ".local/share").join(APP_ID)
}

pub fn autostart_file() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("autostart").join(format!("{APP_ID}.desktop"))
}

fn runtime_path() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(base) if !base.is_empty() => PathBuf::from(base).join(APP_ID),
        // SAFETY: getuid has no failure modes.
        _ => std::env::temp_dir().join(format!("{APP_ID}-{}", unsafe { libc::getuid() })),
    }
}

/// Create the private directory for sockets. They give full control over the mount, so
/// nobody else may own or enter it. Called once at startup.
pub fn prepare_runtime_dir() -> anyhow::Result<()> {
    let path = runtime_path();
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&path)?;
    let info = fs::symlink_metadata(&path)?;
    // SAFETY: getuid has no failure modes.
    if !info.is_dir() || info.uid() != unsafe { libc::getuid() } {
        anyhow::bail!("{} is not owned by the current user", path.display());
    }
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

pub fn socket(name: &str) -> PathBuf {
    runtime_path().join(format!("{name}.sock"))
}
