use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Lock, carrying on if another thread panicked while holding it.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into())
}

/// Absolute path without touching the file system (which could hang on a dead mount).
pub fn absolute(path: &Path) -> PathBuf {
    let full = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for part in full.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

pub fn file_name(path: &str) -> String {
    Path::new(path).file_name().map_or_else(|| path.to_string(), |n| n.to_string_lossy().into_owned())
}

pub fn unix_now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

pub fn which(program: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(program))
        .find(|p| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

pub fn terminate(child: &Child) {
    // SAFETY: plain syscall. The child has not been reaped, so the pid is still ours.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
}

pub fn wait_for(child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => return false,
            _ => return true,
        }
    }
}

/// Ask a child to exit, then insist.
pub fn stop_child(child: &mut Child, patience: Duration) {
    if let Ok(None) = child.try_wait() {
        terminate(child);
        if !wait_for(child, patience) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Open a file, folder or address with the desktop's default application.
pub fn open(target: &str) {
    let spawned = Command::new("xdg-open")
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match spawned {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(e) => log::warn!("xdg-open: {e}"),
    }
}

pub fn human_size(bytes: f64) -> String {
    let mut n = bytes.max(0.0);
    for unit in ["B", "KB", "MB", "GB"] {
        if n < 1024.0 {
            return if unit == "B" || n >= 100.0 { format!("{n:.0} {unit}") } else { format!("{n:.1} {unit}") };
        }
        n /= 1024.0;
    }
    format!("{n:.1} TB")
}

pub fn ago(timestamp: f64) -> String {
    if timestamp <= 0.0 {
        return "never".into();
    }
    let seconds = (unix_now() - timestamp).max(0.0) as u64;
    for (size, name) in [(86400, "day"), (3600, "hour"), (60, "minute")] {
        if seconds >= size {
            let n = seconds / size;
            return format!("{n} {name}{} ago", if n > 1 { "s" } else { "" });
        }
    }
    "just now".into()
}

/// Local calendar date and time.
pub fn local_time(unix: i64) -> libc::tm {
    // SAFETY: tm is plain data and localtime_r only writes to it.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&unix, &mut tm);
        tm
    }
}

pub fn iso_date(unix: i64) -> String {
    let tm = local_time(unix);
    format!("{:04}-{:02}-{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday)
}

pub fn clock() -> String {
    let tm = local_time(unix_now() as i64);
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}
