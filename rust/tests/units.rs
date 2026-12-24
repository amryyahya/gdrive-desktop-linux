mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use common::{read, write, Env};
use gdrive_desktop::app::drive_target;
use gdrive_desktop::settings::{Computer, Settings, SyncPair};
use gdrive_desktop::{paths, rclone, signin, sync, util};

#[test]
fn settings_round_trip_and_unknown_keys() {
    let env = Env::new();
    let mut s = env.settings();
    s.pairs.push(SyncPair { initialized: true, ..SyncPair::new("/a", "fake", "b") });
    s.save();
    write(Settings::file(), &read(Settings::file()).replacen('{', "{\"future\": 1,", 1));
    assert_eq!(Settings::load(), s);
}

#[test]
fn settings_from_python_version() {
    let _env = Env::new();
    std::fs::create_dir_all(paths::config_dir()).unwrap();
    write(Settings::file(), r#"{"account":"g","account_created_by_app":true,"mountpoint":"/m","show_shared_with_me":true,
        "show_shared_drives":true,"cache_size_gb":10,"upload_limit_mb":0.5,"download_limit_mb":0.0,"sync_interval_min":5,
        "sync_paused":false,"notifications":true,"upstreams":{"My Drive":"g:"},
        "pairs":[{"local":"/l","remote":"g","remote_path":"r","id":"abc","initialized":true,"last_success":1.5}]}"#);
    let s = Settings::load();
    assert_eq!((s.account.as_str(), s.pairs[0].id.as_str(), s.pairs[0].initialized), ("g", "abc", true));
    assert_eq!(s.bwlimit(), "512Ki:off");
}

#[test]
fn broken_settings_are_kept() {
    let _env = Env::new();
    std::fs::create_dir_all(paths::config_dir()).unwrap();
    write(Settings::file(), "{oops");
    assert_eq!(Settings::load().account, "");
    assert_eq!(read(Settings::file().with_extension("json.broken")), "{oops");
}

#[test]
fn bandwidth_limit() {
    assert_eq!(Settings::default().bwlimit(), "off");
}

#[test]
fn drive_labels_are_safe_and_unique() {
    let drives = [("1", "A=B/C"), ("2", "A-B-C"), ("3", "My Drive"), ("4", "Shared with me"), ("5", "\"")]
        .map(|(a, b)| (a.to_string(), b.to_string()));
    let ups = rclone::build_upstreams("g", false, &drives, &[("77".into(), "My Drive".into())]);
    let labels: Vec<_> = ups.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(labels, ["My Drive", "A-B-C", "A-B-C (2)", "My Drive (2)", "Shared with me (2)", "-", "My Drive (3)"]);
    assert!(ups[1].1.contains("team_drive=1"));
    assert!(ups[6].1.contains("root_folder_id=77"));
}

#[test]
fn folder_links() {
    let id = "1AbC-dEf_GhIjK";
    for good in [
        id.to_string(), format!(" https://drive.google.com/drive/folders/{id} "),
        format!("https://drive.google.com/drive/u/1/folders/{id}?usp=sharing#x"),
        format!("https://drive.google.com/drive/computers/{id}"),
    ] {
        assert_eq!(rclone::folder_id(&good).as_deref(), Some(id), "{good}");
    }
    for bad in ["", "short", "https://drive.google.com/drive/computers", "https://example.com/1AbC-dEf_GhIjK",
                "1AbCdEfGhIjK,shared_with_me=true", "https://drive.google.com/drive/folders/1AbCdEfGhIjK:x"] {
        assert_eq!(rclone::folder_id(bad), None, "{bad}");
    }
}

#[test]
fn computers_belong_to_their_account() {
    let mut s = Settings { account: "a".into(), ..Default::default() };
    for remote in ["a", "b"] {
        s.computers.push(Computer { remote: remote.into(), name: format!("pc-{remote}"), folder_id: "x".into() });
    }
    assert_eq!(s.account_computers(), [("x".to_string(), "pc-a".to_string())]);
}

#[test]
fn synced_computer_folders_stay_out_of_my_drive() {
    let pc = SyncPair { computer_id: "C1".into(), computer_name: "Lenovo".into(), ..SyncPair::new("/p", "g", "Pictures") };
    assert_eq!(pc.target(), "g,root_folder_id=C1:Pictures");
    assert_eq!(pc.remote_label(), "Lenovo/Pictures");
    assert_eq!(rclone::mkdir_args(&pc)[1], pc.target());
    assert!(rclone::bisync_args(&pc, "off", "/b".as_ref(), false, false).contains(&pc.target()));
    let s = Settings { account: "g".into(), pairs: vec![pc], ..Default::default() };
    assert_eq!(drive_target("/p/a.jpg".as_ref(), &s).unwrap(), "g,root_folder_id=C1:Pictures/a.jpg");
    assert!(sync::check_remote_folder("g", "C1", "Pictures", &s).is_some());
    assert_eq!(sync::check_remote_folder("g", "", "Pictures", &s), None);
    assert_eq!(sync::check_remote_folder("g", "C2", "Pictures", &s), None);
}

#[test]
fn errors_are_readable() {
    let log = "{\"level\":\"info\",\"msg\":\"x\"}\n{\"level\":\"critical\",\"msg\":\"Fatal error: oauth2: invalid_grant\"}\n";
    assert!(rclone::friendly_error(&rclone::clean_error(log)).contains("Sign in again"));
    assert_eq!(rclone::clean_error("2026/01/02 03:04:05 NOTICE: nope\n\n"), "nope");
    assert_eq!(rclone::clean_error("ééééééééééééééé"), "ééééééééééééééé");
}

#[test]
fn runtime_dir_is_private() {
    let _env = Env::new();
    let dir = paths::socket("x").parent().unwrap().metadata().unwrap();
    assert_eq!(dir.permissions().mode() & 0o777, 0o700);
}

#[test]
fn local_overlaps() {
    let env = Env::new();
    let docs = env.home.join("Docs");
    std::fs::create_dir_all(docs.join("sub")).unwrap();
    let mut s = env.settings();
    let check = |p: &Path, s: &Settings| sync::check_local_folder(p.to_str().unwrap(), s);
    assert_eq!(check(&docs, &s), None);
    for bad in [env.home.clone(), "/".into(), env.home.join("nope")] {
        assert!(check(&bad, &s).is_some(), "{bad:?}");
    }
    s.mountpoint = docs.join("sub").to_string_lossy().into();
    assert!(check(&docs, &s).is_some());
    s.mountpoint = env.home.join("GoogleDrive").to_string_lossy().into();
    s.pairs.push(SyncPair::new(docs.to_str().unwrap(), "fake", "x"));
    assert!(check(&docs.join("sub"), &s).is_some());
    std::os::unix::fs::symlink(&docs, env.home.join("alias")).unwrap();
    assert!(check(&env.home.join("alias"), &s).is_some(), "seen through symlinks");
}

#[test]
fn remote_overlaps() {
    let mut s = Settings::default();
    s.pairs.push(SyncPair::new("/l", "fake", "a/b"));
    for bad in ["", "a", "a/b", "a/b/c"] {
        assert!(sync::check_remote_folder("fake", "", bad, &s).is_some(), "{bad}");
    }
    for good in ["a/bc", "x"] {
        assert_eq!(sync::check_remote_folder("fake", "", good, &s), None, "{good}");
    }
}

#[test]
fn old_backups_are_pruned() {
    let _env = Env::new();
    let root = sync::backup_root("p");
    let now = util::unix_now() as i64;
    let recent = util::iso_date(now - 29 * 86400);
    for name in ["2020-01-01", &recent, "other", "1-notes.md"] {
        std::fs::create_dir_all(root.join(name)).unwrap();
    }
    sync::prune_backups("p", now);
    let mut expected = vec!["1-notes.md".to_string(), "other".into(), recent];
    expected.sort();
    assert_eq!(common::names(&root), expected);
}

#[test]
fn drive_targets() {
    let mut s = Settings { mountpoint: "/m/GD".into(), ..Default::default() };
    s.upstreams.insert("My Drive".into(), "g,x=y:".into());
    s.pairs.push(SyncPair::new("/home/me/Docs", "g", "backup"));
    for (path, expected) in [
        ("/m/GD", Some("")), ("/m/GD/My Drive", Some("g,x=y:")), ("/m/GD/My Drive/a/b", Some("g,x=y:a/b")),
        ("/m/GD/Nope/a", None), ("/m/GDx/My Drive", None), ("/m/GD/../x", None),
        ("/home/me/Docs", Some("g:backup")), ("/home/me/Docs/..a", Some("g:backup/..a")), ("/etc", None),
    ] {
        assert_eq!(drive_target(Path::new(path), &s).as_deref(), expected, "{path}");
    }
}

#[test]
fn account_names() {
    assert!(signin::valid_name("google-drive_2"));
    for bad in ["", "-x", "a b", "a:b"] {
        assert!(!signin::valid_name(bad), "{bad}");
    }
}
