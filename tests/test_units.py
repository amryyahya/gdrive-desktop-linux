import os
import stat
from datetime import date
from pathlib import Path

from gdrive_desktop import app as app_module
from gdrive_desktop import paths, rclone, sync
from gdrive_desktop.settings import Settings, SyncPair

from .base import IsolatedCase


class SettingsTest(IsolatedCase):
    def test_round_trip_and_unknown_keys(self):
        self.settings.pairs.append(SyncPair("/a", "fake", "b", initialized=True))
        self.settings.save()
        text = Settings.file().read_text().replace('"account"', '"future": 1, "account"')
        Settings.file().write_text(text)
        self.assertEqual(Settings.load(), self.settings)

    def test_broken_file_is_kept(self):
        Settings.file().parent.mkdir(parents=True)
        Settings.file().write_text("{oops")
        self.assertEqual(Settings.load().account, "")
        self.assertEqual(Settings.file().with_suffix(".json.broken").read_text(), "{oops")

    def test_bwlimit(self):
        self.assertEqual(self.settings.bwlimit(), "off")
        self.settings.upload_limit_mb = 0.5
        self.assertEqual(self.settings.bwlimit(), "512Ki:off")


class RcloneTest(IsolatedCase):
    def test_labels_are_safe_and_unique(self):
        ups = rclone.build_upstreams("g", False, [("1", "A=B/C"), ("2", "A-B-C"), ("3", "My Drive"),
                                                  ("4", "Shared with me"), ("5", '"')])
        self.assertEqual(list(ups), ["My Drive", "A-B-C", "A-B-C (2)", "My Drive (2)", "Shared with me (2)", "-"])
        self.assertIn("team_drive=1", ups["A-B-C"])

    def test_errors_are_readable(self):
        log = '{"level":"info","msg":"x"}\n{"level":"critical","msg":"Fatal error: oauth2: invalid_grant"}\n'
        self.assertIn("Sign in again", rclone.friendly_error(rclone.clean_error(log)))
        self.assertEqual(rclone.clean_error("2026/01/02 03:04:05 NOTICE: nope\n\n"), "nope")

    def test_runtime_dir_is_private(self):
        self.assertEqual(stat.S_IMODE(os.stat(paths.runtime_dir()).st_mode), 0o700)


class ValidationTest(IsolatedCase):
    def test_local_overlaps(self):
        docs = self.home / "Docs"
        (docs / "sub").mkdir(parents=True)
        check = lambda p: sync.check_local_folder(str(p), self.settings)  # noqa: E731
        self.assertIsNone(check(docs))
        self.assertIsNotNone(check(self.home))
        self.assertIsNotNone(check(self.home / "nope"))
        self.settings.mountpoint = str(docs / "sub")
        self.assertIsNotNone(check(docs))
        self.settings.mountpoint = str(self.home / "GoogleDrive")
        self.settings.pairs.append(SyncPair(str(docs), "fake", "x"))
        self.assertIsNotNone(check(docs / "sub"))

    def test_remote_overlaps(self):
        self.settings.pairs.append(SyncPair("/l", "fake", "a/b"))
        check = lambda p: sync.check_remote_folder("fake", p, self.settings)  # noqa: E731
        for bad in ("", "a", "a/b", "a/b/c"):
            self.assertIsNotNone(check(bad), bad)
        for good in ("a/bc", "x"):
            self.assertIsNone(check(good), good)

    def test_computer_folders_stay_out_of_my_drive(self):
        pair = SyncPair("/p", "fake", "Pictures", computer_id="C1", computer_name="Lenovo")
        self.settings.pairs.append(pair)
        self.assertEqual(rclone.mkdir_args(pair)[1], "fake,root_folder_id=C1:Pictures")
        self.assertIn("fake,root_folder_id=C1:Pictures", rclone.bisync_args(pair, self.settings, Path("/b")))
        self.assertEqual(pair.remote_label, "Lenovo/Pictures")
        self.assertIsNone(sync.check_remote_folder("fake", "Pictures", self.settings))
        self.settings.save()
        self.assertEqual(Settings.load().pairs, [pair])

    def test_prune_backups(self):
        root = sync.backup_root("p")
        for name in ("2026-01-01", "2026-03-01", "other"):
            (root / name).mkdir(parents=True)
        sync.prune_backups("p", date(2026, 3, 2))
        self.assertEqual({p.name for p in root.iterdir()}, {"2026-03-01", "other"})


class DriveTargetTest(IsolatedCase):
    def test_mapping(self):
        s = self.settings
        s.mountpoint, s.upstreams = "/m/GD", {"My Drive": "g,x=y:"}
        s.pairs.append(SyncPair("/home/me/Docs", "g", "backup"))
        for path, expected in {
            "/m/GD": "", "/m/GD/My Drive": "g,x=y:", "/m/GD/My Drive/a/b": "g,x=y:a/b",
            "/m/GD/Nope/a": None, "/m/GDx/My Drive": None,
            "/home/me/Docs": "g:backup", "/home/me/Docs/..a": "g:backup/..a", "/etc": None,
        }.items():
            self.assertEqual(app_module.drive_target(path, s), expected, path)
