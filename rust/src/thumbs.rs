//! Thumbnails without downloads: when a folder in the mount is opened, fetch the small
//! previews Google already has and put them in the desktop's shared thumbnail cache, where
//! file managers look first.
//!
//! See the freedesktop.org Thumbnail Managing Standard for the cache layout.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::google::{self, Google};
use crate::settings::{Settings, Shared};
use crate::util::{self, lock};
use crate::{paths, rclone};

/// Marks our files, so that clean-up never removes anyone else's.
const SOFTWARE: &str = "GDrive Desktop";
/// Cache folder and longest side in pixels
const TIERS: [(&str, u32); 3] = [("normal", 128), ("large", 256), ("x-large", 512)];
const CACHE_LIMIT: u64 = 500 * 1024 * 1024;
const PARALLEL: usize = 6;
/// Folders waiting at most; a program walking the whole Drive must not queue all of it.
const MAX_WAITING: usize = 4;
const MAX_PAGES: usize = 3;
const REPEAT_AFTER: Duration = Duration::from_secs(60);
/// Show the first few early in a big folder
const EARLY_REFRESH: usize = 24;

// --- the shared cache -------------------------------------------------------

fn cache_root() -> PathBuf {
    paths::user_cache_dir().join("thumbnails")
}

/// file:// address exactly as KDE and GNOME write it; the cache is keyed on its hash.
pub fn file_uri(path: &str) -> String {
    let mut uri = String::from("file://");
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;:=@/".contains(&b) {
            uri.push(b as char);
        } else {
            uri += &format!("%{b:02X}");
        }
    }
    uri
}

pub fn cache_name(uri: &str) -> String {
    Md5::digest(uri.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Start of a PNG file, where its text fields are.
fn head(path: &Path) -> Vec<u8> {
    let mut data = Vec::new();
    if let Ok(file) = std::fs::File::open(path) {
        let _ = file.take(4096).read_to_end(&mut data);
    }
    data
}

fn find(data: &[u8], needle: &[u8]) -> Option<usize> {
    data.windows(needle.len()).position(|w| w == needle)
}

/// Whether any program has already stored a thumbnail for this version of the file.
fn is_current(name: &str, mtime: i64) -> bool {
    TIERS.iter().all(|(tier, _)| {
        let data = head(&cache_root().join(tier).join(format!("{name}.png")));
        let field = format!("Thumb::MTime\0{mtime}");
        find(&data, field.as_bytes()).is_some_and(|i| !data.get(i + field.len()).is_some_and(u8::is_ascii_digit))
    })
}

/// Write all sizes; returns the bytes used.
fn store(uri: &str, mtime: i64, picture: &image::DynamicImage) -> Result<u64> {
    let (name, mut total) = (cache_name(uri), 0);
    for (tier, side) in TIERS {
        let small = if picture.width().max(picture.height()) > side { picture.thumbnail(side, side) } else { picture.clone() };
        let rgba = small.to_rgba8();
        let mut data = Vec::new();
        let mut encoder = png::Encoder::new(&mut data, rgba.width(), rgba.height());
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        for (key, value) in [("Thumb::URI", uri), ("Thumb::MTime", &mtime.to_string()), ("Software", SOFTWARE)] {
            encoder.add_text_chunk(key.into(), value.into())?;
        }
        encoder.write_header()?.write_image_data(&rgba)?;
        let dir = cache_root().join(tier);
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        // Into place by rename: file managers may be reading.
        let tmp = dir.join(format!(".{name}.gdrive-desktop"));
        std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?.write_all(&data)?;
        std::fs::rename(tmp, dir.join(format!("{name}.png")))?;
        total += data.len() as u64;
    }
    Ok(total)
}

fn delete(name: &str) {
    for (tier, _) in TIERS {
        let file = cache_root().join(tier).join(format!("{name}.png"));
        if find(&head(&file), SOFTWARE.as_bytes()).is_some() {
            let _ = std::fs::remove_file(file);
        }
    }
}

/// What we have stored, to keep it within limits and to remove it again.
#[derive(Default, Serialize, Deserialize)]
struct Index(BTreeMap<String, Entry>);

#[derive(Serialize, Deserialize)]
struct Entry {
    bytes: u64,
    written: f64,
}

impl Index {
    fn file() -> PathBuf {
        paths::state_dir().join("thumbnails.json")
    }

    fn load() -> Self {
        std::fs::read(Self::file()).ok().and_then(|d| serde_json::from_slice(&d).ok()).unwrap_or_default()
    }

    fn save(&self) -> Result<()> {
        std::fs::create_dir_all(paths::state_dir())?;
        let tmp = Self::file().with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(self)?)?;
        Ok(std::fs::rename(tmp, Self::file())?)
    }

    /// Drop the oldest until the rest fits.
    fn trim(&mut self, limit: u64) {
        let mut total: u64 = self.0.values().map(|e| e.bytes).sum();
        let mut by_age: Vec<_> = self.0.iter().map(|(n, e)| (e.written, n.clone())).collect();
        by_age.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (_, name) in by_age {
            if total <= limit {
                break;
            }
            delete(&name);
            total -= self.0.remove(&name).map_or(0, |e| e.bytes);
        }
    }
}

// --- Google -----------------------------------------------------------------

#[derive(Debug, PartialEq)]
struct Preview {
    name: String,
    link: String,
}

trait Previews {
    fn list(&self, folder: &Folder, account: &str) -> Result<(String, Vec<Preview>)>;
    fn picture(&self, preview: &Preview, token: &str) -> Result<image::DynamicImage>;
}

impl Previews for Google {
    fn list(&self, folder: &Folder, account: &str) -> Result<(String, Vec<Preview>)> {
        let mut token = google::access_token(account)?;
        let (mut found, mut page) = (Vec::new(), String::new());
        let q = match &folder.id {
            Some(id) => format!("'{id}' in parents and trashed = false"),
            None => "sharedWithMe = true and trashed = false".into(),
        };
        for _ in 0..MAX_PAGES {
            let mut query = vec![
                ("q", q.as_str()), ("pageSize", "1000"), ("orderBy", "name_natural"),
                ("fields", "nextPageToken,files(name,mimeType,thumbnailLink)"),
                ("supportsAllDrives", "true"), ("includeItemsFromAllDrives", "true"),
            ];
            if let Some(drive) = &folder.drive {
                query.extend([("corpora", "drive"), ("driveId", drive.as_str())]);
            }
            if !page.is_empty() {
                query.push(("pageToken", &page));
            }
            let reply = self.call("files", &query, account, &mut token)?;
            found.extend(reply["files"].as_array().into_iter().flatten().filter_map(preview));
            match reply["nextPageToken"].as_str() {
                Some(next) => page = next.into(),
                None => break,
            }
        }
        Ok((token, found))
    }

    fn picture(&self, preview: &Preview, token: &str) -> Result<image::DynamicImage> {
        if !self.trusted(&preview.link) {
            bail!("unexpected preview address");
        }
        Ok(image::load_from_memory(&self.get(&sized(&preview.link, 512), &[], token, 8 << 20)?)?)
    }
}

fn preview(file: &Value) -> Option<Preview> {
    let kind = file["mimeType"].as_str()?;
    if !(kind.starts_with("image/") || kind.starts_with("video/") || kind == "application/pdf") {
        return None;
    }
    // rclone shows a slash in a name as its full-width twin.
    let name = file["name"].as_str()?.replace('/', "／");
    Some(Preview { name, link: file["thumbnailLink"].as_str()?.into() })
}

/// Google's links end in the size, e.g. "=s220".
fn sized(link: &str, side: u32) -> String {
    match link.rsplit_once("=s") {
        Some((start, size)) if !size.is_empty() && size.bytes().all(|b| b.is_ascii_digit()) => format!("{start}=s{side}"),
        _ => link.into(),
    }
}

/// Where a mounted folder is in Google's terms.
#[derive(Debug, Default, PartialEq)]
struct Folder {
    /// None: the "Shared with me" list
    id: Option<String>,
    /// The shared drive it is in
    drive: Option<String>,
}

fn locate(section: &str, inside: &str, s: &Settings) -> Result<Folder> {
    let base = s.upstreams.get(section).ok_or_else(|| anyhow!("unknown section"))?;
    let option = |key: &str| {
        let (_, rest) = base.split_once(&format!(",{key}="))?;
        Some(rest.split([',', ':']).next()?.to_string())
    };
    let configured = |key: &str| rclone::remote_option(&s.account, key);
    let shared_list = option("shared_with_me").is_some();
    let mut drive = option("team_drive");
    if drive.is_none() && !shared_list {
        drive = configured("team_drive")?;
    }
    let id = if !inside.is_empty() {
        Some(rclone::item_id(&format!("{base}{inside}"))?)
    } else if shared_list {
        None
    } else {
        let root = match option("root_folder_id").or(option("team_drive")) {
            Some(id) => Some(id),
            None => configured("root_folder_id")?.or_else(|| drive.clone()),
        };
        Some(root.unwrap_or_else(|| "root".into()))
    };
    Ok(Folder { id, drive })
}

// --- file manager -----------------------------------------------------------

/// Reload the Dolphin windows that show this folder, as F5 would: Dolphin asks for
/// thumbnails only once per visit.
fn refresh_dolphin(uri: &str) -> zbus::Result<()> {
    let bus = zbus::blocking::connection::Builder::session()?.method_timeout(Duration::from_secs(3)).build()?;
    let names = zbus::blocking::fdo::DBusProxy::new(&bus)?.list_names()?;
    for name in names.iter().filter(|n| n.starts_with("org.kde.dolphin-")) {
        for window in 1..=8 {
            let path = format!("/dolphin/Dolphin_{window}");
            let shown = bus.call_method(Some(name.as_str()), path.as_str(), Some("org.kde.dolphin.MainWindow"), "isUrlOpen", &(uri,));
            let Ok(shown) = shown else { continue };
            if shown.body().deserialize::<bool>()? {
                bus.call_method(Some(name.as_str()), path.as_str(), Some("org.kde.KMainWindow"), "activateAction", &("view_redisplay",))?;
            }
        }
    }
    Ok(())
}

// --- worker -----------------------------------------------------------------

#[derive(Default)]
struct Queue {
    /// Newest last, and served first
    waiting: Vec<String>,
    current: Option<String>,
    finished: HashMap<String, Instant>,
}

struct Inner {
    settings: Shared,
    google: Google,
    queue: Mutex<Queue>,
    wake: Condvar,
    /// Held while the cache is being changed
    index: Mutex<Index>,
    enabled: AtomicBool,
}

#[derive(Clone)]
pub struct Thumbnailer(Arc<Inner>);

impl Thumbnailer {
    pub fn new(settings: Shared) -> Self {
        Self::with_api(settings, google::API)
    }

    pub fn with_api(settings: Shared, base: &str) -> Self {
        let enabled = AtomicBool::new(lock(&settings).thumbnails);
        let inner = Arc::new(Inner {
            settings, enabled,
            google: Google::new(base),
            queue: Mutex::default(),
            wake: Condvar::new(),
            index: Mutex::new(Index::load()),
        });
        let worker = Arc::downgrade(&inner);
        std::thread::spawn(move || {
            while let Some(inner) = worker.upgrade() {
                inner.work();
            }
        });
        Self(inner)
    }

    /// A folder was opened; `folder` is relative to the mount.
    pub fn opened(&self, folder: &str) {
        let folder = folder.trim_matches('/').to_string();
        if folder.is_empty() || !self.0.enabled.load(Ordering::SeqCst) {
            return;
        }
        let mut q = lock(&self.0.queue);
        q.finished.retain(|_, at| at.elapsed() < REPEAT_AFTER);
        // Our own reload of the file manager comes back here, too.
        if q.current.as_ref() == Some(&folder) || q.finished.contains_key(&folder) {
            return;
        }
        q.waiting.retain(|w| *w != folder);
        q.waiting.push(folder);
        if q.waiting.len() > MAX_WAITING {
            q.waiting.remove(0);
        }
        self.0.wake.notify_one();
    }

    /// Turning it off also removes every thumbnail stored so far.
    pub fn set_enabled(&self, enabled: bool) {
        if self.0.enabled.swap(enabled, Ordering::SeqCst) && !enabled {
            *lock(&self.0.queue) = Queue::default();
            let inner = self.0.clone();
            std::thread::spawn(move || {
                let mut index = lock(&inner.index);
                index.trim(0);
                if let Err(e) = index.save() {
                    log::warn!("thumbnail index: {e}");
                }
            });
        }
    }
}

impl Inner {
    /// Wait a while for a folder and handle it.
    fn work(&self) {
        let folder = {
            let q = lock(&self.queue);
            let (mut q, _) = self.wake.wait_timeout_while(q, Duration::from_secs(5), |q| q.waiting.is_empty())
                .unwrap_or_else(|e| e.into_inner());
            let Some(folder) = q.waiting.pop() else { return };
            q.current = Some(folder.clone());
            folder
        };
        let done = self.fetch(&folder).unwrap_or_else(|e| {
            log::info!("thumbnails: {e:#}");
            true
        });
        let mut q = lock(&self.queue);
        q.current = None;
        if done {
            q.finished.insert(folder, Instant::now());
        } else if self.enabled.load(Ordering::SeqCst) {
            q.waiting.insert(0, folder); // continue once the newer folder is served
        }
    }

    fn interrupted(&self) -> bool {
        !self.enabled.load(Ordering::SeqCst) || !lock(&self.queue).waiting.is_empty()
    }

    /// False if interrupted by a more recently opened folder.
    fn fetch(&self, folder: &str) -> Result<bool> {
        let s = lock(&self.settings).clone();
        let (section, inside) = folder.split_once('/').unwrap_or((folder, ""));
        let (token, previews) = self.google.list(&locate(section, inside, &s)?, &s.account)?;
        let dir = util::absolute(Path::new(&s.mountpoint)).join(folder);
        let dir_uri = file_uri(dir.to_str().context("folder name is not UTF-8")?);
        let refresh = || {
            if let Err(e) = refresh_dolphin(&dir_uri) {
                log::debug!("refreshing Dolphin: {e}");
            }
        };

        let (next, stored, failed) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..PARALLEL.min(previews.len()) {
                scope.spawn(|| {
                    while let Some(preview) = previews.get(next.fetch_add(1, Ordering::SeqCst)) {
                        if self.interrupted() {
                            return stop.store(true, Ordering::SeqCst);
                        }
                        match self.one(&dir, preview, &token) {
                            Ok(false) => {}
                            Ok(true) => {
                                if stored.fetch_add(1, Ordering::SeqCst) + 1 == EARLY_REFRESH {
                                    refresh();
                                }
                            }
                            Err(e) => {
                                log::debug!("thumbnail: {e}");
                                // Several in a row: offline or over quota. Don't hammer on.
                                if failed.fetch_add(1, Ordering::SeqCst) >= 20 {
                                    return;
                                }
                            }
                        }
                    }
                });
            }
        });
        let stored = stored.into_inner();
        if stored > 0 {
            log::info!("thumbnails: stored {stored}, failed {}", failed.into_inner());
            let mut index = lock(&self.index);
            index.trim(CACHE_LIMIT);
            index.save()?;
            drop(index);
            if stored != EARLY_REFRESH {
                refresh();
            }
        }
        Ok(!stop.into_inner())
    }

    /// Fetch one thumbnail unless there is a current one. Never reads the file itself.
    fn one(&self, dir: &Path, preview: &Preview, token: &str) -> Result<bool> {
        let path = dir.join(&preview.name);
        // Attributes only. Files the mount shows under another name are skipped.
        let Ok(info) = std::fs::metadata(&path) else { return Ok(false) };
        let uri = file_uri(path.to_str().context("file name is not UTF-8")?);
        let name = cache_name(&uri);
        if !info.is_file() || info.len() == 0 || is_current(&name, info.mtime()) {
            return Ok(false);
        }
        let picture = self.google.picture(preview, token)?;
        let mut index = lock(&self.index);
        if !self.enabled.load(Ordering::SeqCst) {
            return Ok(false); // switched off meanwhile
        }
        let bytes = store(&uri, info.mtime(), &picture)?;
        index.0.insert(name, Entry { bytes, written: util::unix_now() });
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_links() {
        assert_eq!(sized("https://lh3.googleusercontent.com/a=b=s220", 512), "https://lh3.googleusercontent.com/a=b=s512");
        assert_eq!(sized("https://x/y?z=small", 512), "https://x/y?z=small");
    }

    #[test]
    fn uris_match_qt() {
        // Produced by QUrl::fromLocalFile(..).toEncoded()
        assert_eq!(file_uri("/ !\"#$%&'()*+,-./09:;<=>?@AZ[\\]^_`az{|}~é"),
                   "file:///%20!%22%23$%25&'()*+,-./09:;%3C=%3E%3F@AZ%5B%5C%5D%5E_%60az%7B%7C%7D~%C3%A9");
        assert_eq!(cache_name("file:///home/jens/photos/me.png"), "c6ee772d9e49320e97ec29a7eb5b1697");
    }

    #[test]
    fn sections_are_located() {
        let mut s = Settings { account: "g".into(), ..Default::default() };
        for (label, options) in [("Shared with me", "shared_with_me=true"), ("Team", "team_drive=T1"), ("PC", "root_folder_id=C1")] {
            s.upstreams.insert(label.into(), format!("g,{options},export_formats=link.html:"));
        }
        assert_eq!(locate("Shared with me", "", &s).unwrap(), Folder::default());
        assert_eq!(locate("Team", "", &s).unwrap(), Folder { id: Some("T1".into()), drive: Some("T1".into()) });
        assert!(locate("Nope", "", &s).is_err());
    }
}
