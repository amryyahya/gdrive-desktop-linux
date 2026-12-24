//! Thin layer over the rclone binary: one-shot commands, the RC API, command lines.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};

use crate::settings::{Settings, SyncPair};
use crate::{paths, util, APP_ID};

/// First release with the bisync flags we rely on.
pub const MIN_VERSION: (u32, u32) = (1, 66);
pub const MY_DRIVE: &str = "My Drive";
pub const SHARED_WITH_ME: &str = "Shared with me";
/// Google Docs/Sheets/Slides have no file content; expose them as links to the web editor.
const DOC_FORMAT: &str = "link.html";

/// Reduce rclone's stderr to its last meaningful line.
pub fn clean_error(text: &str) -> String {
    let line_text = |line: &str| -> Option<String> {
        let mut line = line.trim().to_string();
        if line.starts_with('{') {
            if let Some(msg) = serde_json::from_str::<Value>(&line).ok().and_then(|v| Some(v["msg"].as_str()?.trim().to_string())) {
                line = msg;
            }
        }
        let mut rest = line.as_str();
        // "2026/01/02 03:04:05 "
        let b = rest.as_bytes();
        if b.len() > 20 && b[4] == b'/' && b[7] == b'/' && b[10] == b' ' && b[13] == b':' && b[19] == b' ' {
            rest = &rest[20..];
        }
        for prefix in ["CRITICAL", "ERROR", "NOTICE", "Fatal error", "Error"] {
            if let Some(after) = rest.strip_prefix(prefix).and_then(|r| r.trim_start().strip_prefix(':')) {
                rest = after.trim_start();
                break;
            }
        }
        (!rest.is_empty()).then(|| rest.to_string())
    };
    text.lines().rev().find_map(line_text).unwrap_or_else(|| "rclone failed without an error message".into())
}

pub fn friendly_error(text: &str) -> String {
    let low = text.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| low.contains(n));
    if has(&["invalid_grant", "token expired", "empty token", "unauthorized_client", "invalid_client", "deleted_client"]) {
        "Google rejected the saved sign-in. Sign in again from Settings.".into()
    } else if has(&["no such host", "network is unreachable", "connection refused", "i/o timeout",
                    "temporary failure in name resolution"]) {
        "Can't reach Google Drive. Check your internet connection.".into()
    } else {
        text.into()
    }
}

pub fn command() -> Command {
    let mut cmd = Command::new("rclone");
    // Own process group, so that Ctrl+C in a terminal reaches only us and we unmount in order.
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).process_group(0);
    cmd
}

pub fn run<S: AsRef<str>>(args: &[S], timeout: u64) -> Result<String> {
    run_until(args, timeout, &|| false)
}

/// Run a command to completion, giving up early once `interrupted` returns true.
pub fn run_until<S: AsRef<str>>(args: &[S], timeout: u64, interrupted: &dyn Fn() -> bool) -> Result<String> {
    let mut child = command()
        .args(args.iter().map(AsRef::as_ref))
        .arg("--ask-password=false")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Can't start rclone")?;
    let slurp = |stream: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut data = Vec::new();
            if let Some(mut s) = stream {
                let _ = s.read_to_end(&mut data);
            }
            String::from_utf8_lossy(&data).into_owned()
        })
    };
    let out = slurp(child.stdout.take().map(|s| Box::new(s) as _));
    let err = slurp(child.stderr.take().map(|s| Box::new(s) as _));
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let stop = interrupted();
        if stop || Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(if stop { "Interrupted" } else { "Timed out waiting for Google Drive" });
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    let (out, err) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
    if !status.success() {
        bail!(friendly_error(&clean_error(&err)));
    }
    Ok(out)
}

pub fn version() -> Result<(u32, u32)> {
    let text = run(&["version"], 10)?;
    let mut parts = text
        .split_whitespace()
        .find_map(|w| w.strip_prefix('v'))
        .unwrap_or_default()
        .split(|c: char| !c.is_ascii_digit())
        .map(|n| n.parse().unwrap_or(0));
    Ok((parts.next().unwrap_or(0), parts.next().unwrap_or(0)))
}

/// What is missing on this system, if anything.
pub fn check_requirements() -> Option<String> {
    if util::which("rclone").is_none() {
        return Some("rclone is not installed. Install it with your package manager, e.g. “sudo dnf install rclone”.".into());
    }
    if util::which("fusermount3").is_none() {
        return Some("FUSE 3 is not installed. Install the “fuse3” package.".into());
    }
    let (min_major, min_minor) = MIN_VERSION;
    match version() {
        Err(e) => Some(e.to_string()),
        Ok(v) if v < MIN_VERSION => {
            Some(format!("rclone {}.{} is too old; {min_major}.{min_minor} or newer is needed.", v.0, v.1))
        }
        Ok(_) => None,
    }
}

// --- accounts ---------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    pub name: String,
    pub has_client_id: bool,
}

fn config() -> Result<serde_json::Map<String, Value>> {
    Ok(serde_json::from_str(&run(&["config", "dump"], 15)?)?)
}

/// Google Drive remotes in the user's rclone config that have been signed in.
pub fn accounts() -> Result<Vec<Account>> {
    let filled = |cfg: &Value, key: &str| cfg[key].as_str().is_some_and(|s| !s.is_empty());
    let mut found: Vec<_> = config()?
        .iter()
        .filter(|(_, c)| {
            c["type"] == "drive"
                && ["token", "service_account_file", "service_account_credentials"].iter().any(|k| filled(c, k))
        })
        .map(|(name, c)| Account { name: name.clone(), has_client_id: filled(c, "client_id") })
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

pub fn remote_names() -> Result<HashSet<String>> {
    Ok(config()?.keys().cloned().collect())
}

pub fn delete_remote(name: &str) -> Result<()> {
    run(&["config", "delete", name], 15).map(drop)
}

#[derive(Clone, Debug, Default)]
pub struct Quota {
    pub used: Option<f64>,
    pub total: Option<f64>,
    pub trashed: Option<f64>,
}

pub fn about(account: &str) -> Result<Quota> {
    let v: Value = serde_json::from_str(&run(&["about", &format!("{account}:"), "--json"], 45)?)?;
    Ok(Quota { used: v["used"].as_f64(), total: v["total"].as_f64(), trashed: v["trashed"].as_f64() })
}

pub fn shared_drives(account: &str, interrupted: &dyn Fn() -> bool) -> Result<Vec<(String, String)>> {
    let v: Value = serde_json::from_str(&run_until(&["backend", "drives", &format!("{account}:")], 60, interrupted)?)?;
    let text = |d: &Value, key: &str| Some(d[key].as_str()?.to_string());
    Ok(v.as_array().into_iter().flatten().filter_map(|d| Some((text(d, "id")?, text(d, "name")?))).collect())
}

/// The account's My Drive, or one of its computers, as the part of a target before the colon.
pub fn root(account: &str, computer_id: &str) -> String {
    if computer_id.is_empty() { account.into() } else { format!("{account},root_folder_id={computer_id}") }
}

/// `root` as returned by [`root`]
pub fn list_dirs(root: &str, path: &str) -> Result<Vec<String>> {
    let target = format!("{root}:{path}");
    let v: Value = serde_json::from_str(&run(&["lsjson", "--dirs-only", "--no-modtime", "--no-mimetype", &target], 60)?)?;
    let mut names: Vec<_> =
        v.as_array().into_iter().flatten().filter_map(|d| Some(d["Name"].as_str()?.to_string())).collect();
    names.sort_by_key(|n| n.to_lowercase());
    Ok(names)
}

/// Folder ID from a drive.google.com link, or a bare ID. The strict character set also
/// keeps anything with a meaning in rclone's remote syntax out.
pub fn folder_id(link: &str) -> Option<String> {
    let link = link.trim();
    let id = if link.contains('/') {
        let (_, rest) = ["/folders/", "/computers/"].iter().find_map(|s| link.split_once(s))?;
        rest.split(['/', '?', '#']).next()?
    } else {
        link
    };
    let valid = id.len() >= 10 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    valid.then(|| id.to_string())
}

/// Fails if the account can't open the folder.
pub fn check_folder(account: &str, folder_id: &str) -> Result<()> {
    run(&["lsjson", "--dirs-only", &format!("{account},root_folder_id={folder_id}:")], 60).map(drop)
}

/// One setting of an account from rclone's config; None if unset.
pub fn remote_option(account: &str, key: &str) -> Result<Option<String>> {
    Ok(config()?.get(account).and_then(|c| c[key].as_str()).filter(|v| !v.is_empty()).map(str::to_string))
}

/// Google's ID of an item, and whether it is a folder.
fn stat(target: &str) -> Result<(String, bool)> {
    // `lsjson --stat` knows no ID for folders, so look the item up in its parent.
    let (base, path) = target.split_once(':').context("not a Drive path")?;
    let (parent, name) = path.trim_end_matches('/').rsplit_once('/').unwrap_or(("", path.trim_end_matches('/')));
    let (fs, remote) = (format!("fs={base}:{parent}"), format!("remote={name}"));
    let reply: Value = serde_json::from_str(&run(&["rc", "--loopback", "operations/stat", &fs, &remote], 60)?)?;
    let v = &reply["item"];
    // Shortcuts report "target\tshortcut".
    let id = v["ID"].as_str().unwrap_or_default().split('\t').next().unwrap_or_default();
    if id.is_empty() {
        bail!("Google Drive did not return an ID for this item");
    }
    Ok((id.to_string(), v["IsDir"] == true))
}

pub fn item_id(target: &str) -> Result<String> {
    Ok(stat(target)?.0)
}

/// Address of a file or folder on drive.google.com. Does not change its sharing.
pub fn web_url(target: &str) -> Result<String> {
    let (id, is_dir) = stat(target)?;
    Ok(if is_dir {
        format!("https://drive.google.com/drive/folders/{id}")
    } else {
        format!("https://drive.google.com/open?id={id}")
    })
}

// --- mount ------------------------------------------------------------------

/// Name of the helper remote. It must stay stable: rclone files not-yet-uploaded data in
/// its cache under this name.
pub fn mount_remote(account: &str) -> String {
    format!("{APP_ID}-{account}")
}

pub type Upstreams = Vec<(String, String)>;

/// `drives` and `computers` are (ID, name) pairs.
pub fn build_upstreams(
    account: &str, shared_with_me: bool, drives: &[(String, String)], computers: &[(String, String)],
) -> Upstreams {
    let fmt = format!("export_formats={DOC_FORMAT}");
    let mut result = vec![(MY_DRIVE.to_string(), format!("{account},{fmt}:"))];
    if shared_with_me {
        result.push((SHARED_WITH_ME.into(), format!("{account},shared_with_me=true,{fmt}:")));
    }
    let sections = drives.iter().map(|d| ("team_drive", d)).chain(computers.iter().map(|c| ("root_folder_id", c)));
    for (option, (id, name)) in sections {
        // '=' and '/' have a meaning in combine upstreams, '"' in its list syntax.
        let clean: String =
            name.chars().map(|c| if matches!(c, '=' | '/' | '"') || c.is_control() { '-' } else { c }).collect();
        let base = if clean.trim().is_empty() { "Shared drive" } else { clean.trim() };
        // "Shared with me" is reserved even when hidden, so it never changes meaning.
        let taken = |l: &str| l == SHARED_WITH_ME || l == "." || l == ".." || result.iter().any(|(k, _)| k == l);
        let label = std::iter::once(base.to_string())
            .chain((2..).map(|n| format!("{base} ({n})")))
            .find(|l| !taken(l))
            .expect("endless candidates");
        result.push((label, format!("{account},{option}={id},{fmt}:")));
    }
    result
}

pub fn save_mount_remote(account: &str, upstreams: &Upstreams) -> Result<()> {
    let value: Vec<_> = upstreams.iter().map(|(label, remote)| format!("\"{label}={remote}\"")).collect();
    let upstreams = format!("upstreams={}", value.join(" "));
    run(&["config", "create", &mount_remote(account), "combine", &upstreams, "--non-interactive"], 15).map(drop)
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

pub fn mount_args(s: &Settings) -> Vec<String> {
    strings(&[
        "mount", &format!("{}:", mount_remote(&s.account)), &s.mountpoint,
        "--vfs-cache-mode", "full",
        "--vfs-cache-max-size", &format!("{}Gi", s.cache_size_gb),
        "--vfs-cache-max-age", "720h",
        "--vfs-cache-min-free-space", "1Gi",
        "--vfs-write-back", "5s",
        "--vfs-fast-fingerprint",
        "--cache-dir", &paths::cache_dir().to_string_lossy(),
        "--dir-cache-time", "10m",
        "--poll-interval", "15s",
        "--umask", "077",
        "--bwlimit", &s.bwlimit(),
        "--rc", "--rc-addr", &format!("unix://{}", paths::socket("mount").display()), "--rc-no-auth",
        // The detailed log tells which folders are opened, see `mount::opened_folder`.
        "--use-json-log", "--log-level", if s.thumbnails { "DEBUG" } else { "NOTICE" },
        "--ask-password=false",
    ])
}

// --- two-way sync -----------------------------------------------------------

/// Keep in step with `sync::is_ignored`.
const SYNC_EXCLUDES: [&str; 5] = ["*.partial", ".~lock.*#", "~$*", ".Trash-*/**", ".directory"];

pub fn mkdir_args(pair: &SyncPair) -> Vec<String> {
    strings(&["mkdir", &pair.target(), "--use-json-log", "--ask-password=false"])
}

pub fn bisync_args(pair: &SyncPair, bwlimit: &str, backup_dir: &Path, resync: bool, force: bool) -> Vec<String> {
    let mut args = strings(&[
        "bisync", &pair.local, &pair.target(),
        "--workdir", &paths::state_dir().join("sync").join(&pair.id).to_string_lossy(),
        // Survive interruptions, but never guess when a listing looks wrong.
        "--resilient", "--recover", "--max-lock", "2m",
        "--conflict-resolve", "newer", "--conflict-loser", "num",
        "--create-empty-src-dirs",
        "--backup-dir1", &backup_dir.to_string_lossy(),
        "--drive-skip-gdocs", "--drive-skip-dangling-shortcuts",
        "--bwlimit", bwlimit,
        "--use-json-log", "-v", "--stats", "0", "--ask-password=false",
    ]);
    for pattern in SYNC_EXCLUDES {
        args.extend(strings(&["--exclude", pattern]));
    }
    if resync {
        args.extend(strings(&["--resync", "--resync-mode", "newer"]));
    }
    if force {
        args.push("--force".into());
    }
    args
}

// --- remote control ---------------------------------------------------------

/// Call rclone's RC API over its unix socket. HTTP/1.0 keeps the reply unchunked and
/// closes the connection, so no HTTP library is needed.
pub fn rc(socket: &Path, method: &str, params: Value, timeout: Option<Duration>) -> Result<Value> {
    let exchange = || -> Result<(String, Value)> {
        let mut stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(timeout)?;
        stream.set_write_timeout(timeout)?;
        let body = params.to_string();
        write!(stream, "POST /{method} HTTP/1.0\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())?;
        let mut reply = Vec::new();
        stream.read_to_end(&mut reply)?;
        let reply = String::from_utf8_lossy(&reply);
        let (head, body) = reply.split_once("\r\n\r\n").ok_or_else(|| anyhow!("incomplete reply"))?;
        let status = head.split_whitespace().nth(1).unwrap_or_default().to_string();
        Ok((status, serde_json::from_str(body)?))
    };
    let (status, body) = exchange().map_err(|e| anyhow!("rclone is not responding ({e})"))?;
    if status != "200" {
        bail!(friendly_error(body["error"].as_str().unwrap_or("unknown rclone error")));
    }
    Ok(body)
}

pub fn mount_rc(method: &str, params: Value) -> Result<Value> {
    rc(&paths::socket("mount"), method, params, Some(Duration::from_secs(5)))
}

pub fn no_params() -> Value {
    json!({})
}
