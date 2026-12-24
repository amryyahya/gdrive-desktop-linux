# GDrive Desktop (Rust)

The main version of GDrive Desktop: one self-contained program. See [`../README.md`](../README.md) for what the
app does, how Google sign-in works and how synced folders protect your files. This page covers the code.

It shares its settings with the older Python version; only one of the two can run at a time, and switching
between them needs no migration.

## Install

    ./install.sh              # builds, then installs for the current user only
    ./install.sh --uninstall

Needs a recent stable Rust and a C compiler to build, and rclone 1.66+ and fuse3 to run.

## Syncing with a computer

After adding a computer in Settings, choose it under "Folder in Google Drive" when adding a synced folder.
If that computer still runs Google Drive, changes and deletions made here reach it, too.

## Thumbnails

When you open a folder in the Drive folder, the app fetches the small previews Google already has for its
photos, videos and PDFs (tens of KB each) and stores them in `~/.cache/thumbnails`, where file managers look
first. The files themselves are not downloaded, and files Google has no preview for keep their normal icon.

- At most 500 MB is kept, oldest removed first. Turning the option off in Settings removes them all.
- For the first 3000 files of a folder; items at the very top of the Drive folder have none.
- Dolphin shows stored thumbnails for videos only up to the size set under Configure Dolphin > Interface >
  Previews for remote files. Raising it also makes Dolphin download files that have no thumbnail yet.

## Layout

| File | Purpose |
|---|---|
| `src/rclone.rs` | Everything about calling rclone: commands, remote-control socket, arguments |
| `src/mount.rs` | Supervisor thread that keeps the Drive folder mounted |
| `src/sync.rs` | Manager thread for two-way synced folders, and file watching |
| `src/thumbs.rs` | Fetches Google's small previews into the desktop's thumbnail cache |
| `src/changes.rs` | Asks Google every 15 seconds what changed, to sync folders soon after |
| `src/google.rs` | The few Google API calls rclone has no command for |
| `src/signin.rs` | Google sign-in through rclone |
| `src/app.rs` | Controller on the UI thread: connects the engine, window, tray and IPC |
| `ui/app.slint` | The window |

## Tests

`tests/run.sh` runs all tests in parallel, with real rclone mounts and a local folder in place of Drive.
`SHOTS=/some/folder cargo test --test window` also saves a picture of every page.

Licensed under GPL-3.0-or-later, like the rest of the project (see `../LICENSE`). The UI toolkit,
[Slint](https://slint.dev), is used under its GPLv3 license.
