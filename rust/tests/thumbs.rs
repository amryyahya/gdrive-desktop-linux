//! Thumbnails end to end: a real mount, and a local stand-in for Google's API.
mod common;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{names, shared, wait, write, Env};
use gdrive_desktop::mount::{MountManager, Phase};
use gdrive_desktop::settings::Shared;
use gdrive_desktop::thumbs::{cache_name, file_uri, Thumbnailer};
use gdrive_desktop::{Event, Sink};

struct Fixture {
    env: Env,
    manager: MountManager,
    thumbs: Thumbnailer,
    requests: Arc<Mutex<Vec<String>>>,
    _settings: Shared,
}

fn jpeg(w: u32, h: u32) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(w, h, image::Rgb([200, 30, 90])).write_to(&mut out, image::ImageFormat::Jpeg).unwrap();
    out.into_inner()
}

/// Answers like Google: a file list, and pictures. The first request finds its token expired.
fn google(requests: Arc<Mutex<Vec<String>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let own = base.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let (mut line, mut auth) = (String::new(), false);
            reader.read_line(&mut line).unwrap();
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) <= 2 {
                    break;
                }
                auth |= header.trim().eq_ignore_ascii_case("authorization: Bearer t0ken");
            }
            let path = line.split(' ').nth(1).unwrap_or_default().to_string();
            let first = {
                let mut seen = requests.lock().unwrap();
                seen.push(path.clone());
                seen.len() == 1
            };
            let (status, body) = if first || !auth {
                ("401 Unauthorized", Vec::new())
            } else if path.starts_with("/files?") {
                let file = |name: &str, kind: &str, link: String| serde_json::json!({ "name": name, "mimeType": kind, "thumbnailLink": link });
                let files = [
                    file("photo é.jpg", "image/jpeg", format!("{own}/photo=s220")),
                    file("clip.mp4", "video/mp4", format!("{own}/clip=s220")),
                    file("notes.txt", "text/plain", format!("{own}/notes=s220")),
                    file("elsewhere.jpg", "image/jpeg", format!("{own}/elsewhere=s220")),
                    file("evil.jpg", "image/jpeg", "http://127.0.0.1:9/evil=s220".into()),
                ];
                ("200 OK", serde_json::json!({ "files": files }).to_string().into_bytes())
            } else {
                ("200 OK", jpeg(512, 384))
            };
            let mut stream = reader.into_inner();
            let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = stream.write_all(&body);
        }
    });
    base
}

impl Fixture {
    fn new() -> Self {
        let env = Env::new();
        let conf = env.home.join("rclone.conf");
        write(&conf, &format!("{}token = {{\"access_token\":\"t0ken\"}}\n", common::read(&conf)));
        for name in ["photo é.jpg", "clip.mp4", "notes.txt", "evil.jpg"] {
            write(env.cloud.join(name), &"original ".repeat(1000));
        }
        let requests = Arc::default();
        let settings = shared(env.settings());
        let thumbs = Thumbnailer::with_api(settings.clone(), &google(Arc::clone(&requests)));
        let sink: Sink = {
            let thumbs = thumbs.clone();
            Arc::new(move |e| if let Event::FolderOpened(f) = e { thumbs.opened(&f) })
        };
        let manager = MountManager::new(settings.clone(), sink);
        manager.start();
        wait("mount", || manager.status().phase == Phase::Mounted);
        Self { env, manager, thumbs, requests, _settings: settings }
    }

    fn cached(&self, tier: &str, name: &str) -> std::path::PathBuf {
        let uri = file_uri(self.env.drive().join(name).to_str().unwrap());
        self.env.home.join(format!(".cache/thumbnails/{tier}/{}.png", cache_name(&uri)))
    }
}

#[test]
fn thumbs_appear_without_downloading() {
    let f = Fixture::new();
    assert_eq!(names(&f.env.drive()).len(), 4); // opening the folder is what sets it off
    wait("thumbnails", || f.cached("x-large", "photo é.jpg").exists() && f.cached("x-large", "clip.mp4").exists());
    std::thread::sleep(Duration::from_millis(300));

    for (tier, side) in [("normal", 128), ("large", 256), ("x-large", 512)] {
        assert_eq!(names(&f.env.home.join(".cache/thumbnails").join(tier)).len(), 2, "{tier}: only media that exists");
        let file = std::fs::File::open(f.cached(tier, "photo é.jpg")).unwrap();
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
        let reader = png::Decoder::new(std::io::BufReader::new(file)).read_info().unwrap();
        assert_eq!(reader.info().width.max(reader.info().height), side);
        let text = |key: &str| reader.info().uncompressed_latin1_text.iter().find(|t| t.keyword == key).unwrap().text.clone();
        let path = f.env.drive().join("photo é.jpg");
        assert_eq!(text("Thumb::URI"), file_uri(path.to_str().unwrap()));
        assert_eq!(text("Thumb::MTime"), path.metadata().unwrap().mtime().to_string());
    }
    let downloaded = |e: &std::path::Path| std::fs::read_dir(e).map_or(0, |d| d.count());
    let vfs = f.env.home.join(".cache/gdrive-desktop/vfs/gdrive-desktop-fake/My Drive");
    assert_eq!(downloaded(&vfs), 0, "no original was read");
    let requests = f.requests.lock().unwrap().clone();
    assert_eq!(requests.iter().filter(|r| r.starts_with("/files")).count(), 2, "retried with a renewed token");
    assert!(requests.iter().any(|r| r == "/photo=s512"), "asks for the larger size");
    assert!(!requests.iter().any(|r| r.contains("elsewhere") || r.contains("notes")));

    // Nothing is fetched again
    names(&f.env.drive());
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(f.requests.lock().unwrap().len(), requests.len());

    // Turning it off removes ours, and only ours
    let foreign = f.env.home.join(".cache/thumbnails/large/0123.png");
    write(&foreign, "someone else's");
    write(f.cached("large", "clip.mp4"), "replaced by another program");
    f.thumbs.set_enabled(false);
    wait("removal", || !f.cached("x-large", "photo é.jpg").exists() && !f.cached("normal", "clip.mp4").exists());
    assert!(foreign.exists() && f.cached("large", "clip.mp4").exists());
    f.thumbs.opened("My Drive");
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(f.requests.lock().unwrap().len(), requests.len());
    f.manager.stop();
}

#[test]
fn thumbs_leave_current_ones_alone() {
    let f = Fixture::new();
    let mtime = f.env.drive().join("clip.mp4").metadata().unwrap().mtime();
    let mine = format!("PNG tEXtThumb::MTime\0{mtime}\0\0\0");
    for tier in ["normal", "large", "x-large"] {
        std::fs::create_dir_all(f.env.home.join(".cache/thumbnails").join(tier)).unwrap();
        write(f.cached(tier, "clip.mp4"), &mine);
    }
    names(&f.env.drive());
    wait("thumbnail", || f.cached("x-large", "photo é.jpg").exists());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(common::read(f.cached("large", "clip.mp4")), mine);
    assert!(!f.requests.lock().unwrap().iter().any(|r| r.contains("clip")));
    f.manager.stop();
}

/// Needs Dolphin. Run it in a session bus of its own, on a display of your choice:
/// TEST_BUS=1 QT_QPA_PLATFORM=... dbus-run-session <this test> --ignored dolphin
#[test]
#[ignore]
fn thumbs_refresh_a_real_dolphin() {
    let bus = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap();
    assert!(std::env::var("TEST_BUS").is_ok(), "would touch the real desktop");
    let platform = std::env::var("DOLPHIN_PLATFORM").unwrap();
    let f = Fixture::new();
    std::env::set_var("DBUS_SESSION_BUS_ADDRESS", bus);
    let mut dolphin = std::process::Command::new("dolphin").arg("--new-window").arg(f.env.drive())
        .env("QT_QPA_PLATFORM", platform).stderr(std::process::Stdio::null()).spawn().unwrap();
    wait("thumbnail", || f.cached("x-large", "photo é.jpg").exists());
    std::thread::sleep(Duration::from_secs(12));
    dolphin.kill().unwrap();
    dolphin.wait().unwrap();
    f.manager.stop();
}
