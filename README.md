# GDrive Desktop for Linux

An unofficial Google Drive client for Linux, **written in Rust**: a small tray app with a
[Slint](https://slint.dev) window that uses [rclone](https://rclone.org) as its engine.
Not made or endorsed by Google.

![Synced folders, each with its state; one asks what to do after many files were deleted](docs/synced-folders.png)

| Home | Activity |
|---|---|
| ![Connection, storage use and transfers](docs/home.png) | ![Recently synced, uploaded and removed files](docs/activity.png) |

- **Drive as a folder** (`~/GoogleDrive`): My Drive, Shared with me, shared drives and Computers. Files
  download when opened and upload after saving. Google Docs, Sheets and Slides appear as links to the web editor.
- **Synced folders**: two-way sync between local folders and Drive, available offline. Local changes sync
  within seconds, changes made in Drive usually within half a minute.
- **Thumbnails without downloads**: photos, videos and PDFs show Google's own small previews.
- **Computers**: open and sync folders from Drive's "Computers" section, added by link.
- Tray status, activity list, storage use, bandwidth limits, start at login.
- Dolphin right-click menu: open on the web, copy link (never changes who has access).

## Install

Download `gdrive-desktop-linux-x86_64.tar.gz` from the
[latest release](https://github.com/amryyahya/gdrive-desktop-linux/releases/latest), then:

    sudo dnf install rclone fuse3      # Fedora; for Debian and Ubuntu see below
    tar -xzf gdrive-desktop-linux-x86_64.tar.gz
    cd gdrive-desktop-linux-x86_64
    ./install.sh                       # for the current user only; no root

Then start **GDrive Desktop** from the app menu. `./install.sh --uninstall` removes it again and keeps your
files and settings.

It needs a 64-bit Intel or AMD PC, a system from 2022 or later (glibc 2.35+), and rclone 1.66 or newer.

**Debian and Ubuntu** come with an rclone that is too old. Install fuse3 with `sudo apt install fuse3`, and
rclone with the `.deb` file from [rclone.org](https://rclone.org/downloads/).

### Build it yourself

With a recent stable Rust and a C compiler as well:

    git clone https://github.com/amryyahya/gdrive-desktop-linux
    cd gdrive-desktop-linux/rust
    ./install.sh

Developed and tested on Fedora with KDE Plasma. GNOME needs an extension to show tray icons.
This is an early version: keep another copy of important files, and please
[report problems](https://github.com/amryyahya/gdrive-desktop-linux/issues/new/choose).

## Google sign-in

Create your own OAuth client: <https://rclone.org/drive/#making-your-own-client-id>. rclone's shared
client is being retired during 2026. While your Google Cloud app is in "Testing" mode, Google expires
sign-ins after 7 days; publish the app to avoid that.

Accounts already in your rclone config can be used directly. Credentials live only in rclone's config.
The app adds one helper entry there, named `gdrive-desktop-<account>`.

## How synced folders protect your files

- The first sync merges both sides and deletes nothing.
- If a file changed on both sides, the newer one wins and the other is kept as `name.conflict1`.
- If more than half the files disappear, or one side is suddenly empty, sync stops and asks.
- Local files that a sync deletes or replaces are kept for 30 days in
  `~/.local/share/gdrive-desktop/backups`. Files deleted from Drive go to Drive's trash.

## Limitations

One account at a time. Google Docs are skipped in synced folders. The Drive folder needs a connection,
except for files already in the cache. Deleting a big folder in the Drive folder is slow, since file managers
delete it file by file; drive.google.com does it in one step.

## Development

The code is in [`rust/`](rust/); [`rust/README.md`](rust/README.md) describes its layout and how thumbnails
work. `rust/tests/run.sh` runs all tests in parallel with real rclone mounts, using a local folder in place
of Drive. Logs: `~/.local/state/gdrive-desktop/app.log`

## Python version

The app began as a Python/PyQt6 program, which is still here in `gdrive_desktop/`. It lacks thumbnails, adding
Computers and quick syncing of changes made in Drive (it checks every 5 minutes). It shares its settings
with the Rust version, and only one of the two can run at a time.

It needs Python 3.10+ and PyQt6 (with QtSvg) instead of Rust. Install it with `./install.sh` in the main
folder, or run it with `python3 -m gdrive_desktop`. Its tests: `tests/run.sh`

## License

Copyright (C) 2026 Amry Yahya. Free software under the GNU General Public License, version 3 or (at your
option) any later version; see `LICENSE`. It comes without any warranty.

Google Drive is a trademark of Google LLC. This project is not affiliated with Google.
