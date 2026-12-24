# GDrive Desktop

An unofficial Google Drive client for Linux: a Qt tray app that uses
[rclone](https://rclone.org) as its engine. Not made or endorsed by Google.

- **Drive as a folder** (`~/GoogleDrive`): My Drive, Shared with me and shared drives. Files download
  when opened and upload after saving. Google Docs, Sheets and Slides appear as links to the web editor.
- **Synced folders**: two-way sync between local folders and My Drive, available offline.
- Tray status, activity list, storage use, bandwidth limits, start at login.
- Dolphin right-click menu: open on the web, copy link (never changes who has access).

## Install

    ./install.sh              # current user only, no root
    ./install.sh --uninstall

Needs Python 3.10+, PyQt6 (with QtSvg), rclone 1.66+ and fuse3. To run without installing:
`python3 -m gdrive_desktop`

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

Local changes sync within seconds; changes made in Drive are picked up every 5 minutes (configurable),
or usually within half a minute in the Rust version.

## Limitations

One account at a time. Drive's "Computers" can be added by link in the Rust version only (Settings). Google Docs are skipped in synced folders. The mounted folder needs a connection,
except for files already in the cache.

## Development

`tests/run.sh` runs all tests in parallel with real rclone mounts, using a local folder in place of Drive.
Logs: `~/.local/state/gdrive-desktop/app.log`

## Rust version

`rust/` holds a port to Rust with the same features and settings, plus Computers, thumbnails without
downloads, and quick syncing of changes made in Drive. See `rust/README.md`.

## License

Copyright (C) 2026 Amry Yahya. Free software under the GNU General Public License, version 3 or (at your
option) any later version; see `LICENSE`. It comes without any warranty.

Google Drive is a trademark of Google LLC. This project is not affiliated with Google.
