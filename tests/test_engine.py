"""End-to-end tests against the real rclone binary and real FUSE mounts."""

import os
import shutil
import signal
from pathlib import Path
from unittest import mock

from gdrive_desktop import app as app_module
from gdrive_desktop import mount, rclone, sync
from gdrive_desktop.mount import MountManager
from gdrive_desktop.settings import Settings, SyncPair
from gdrive_desktop.sync import SyncManager

from .base import IsolatedCase, app


class MountTest(IsolatedCase):
    def setUp(self):
        super().setUp()
        (self.cloud / "hello.txt").write_text("hello")
        self.manager = self.make()
        self.drive = Path(self.settings.mountpoint) / "My Drive"

    def make(self):
        manager = MountManager(self.settings)
        self.addCleanup(lambda: mount.mount_entry(self.settings.mountpoint)
                        and mount.unmount(self.settings.mountpoint))
        self.addCleanup(manager.shutdown)
        return manager

    def up(self, manager):
        manager.start()
        self.wait(lambda: manager.state in (mount.MOUNTED, mount.ERROR), what="mount")
        self.assertEqual(manager.state, mount.MOUNTED, manager.message)

    def test_read_write_activity_and_shutdown(self):
        seen = []
        self.manager.activity.connect(seen.extend)
        self.up(self.manager)
        self.assertEqual((self.drive / "hello.txt").read_text(), "hello")
        (self.drive / "new.txt").write_text("data")
        self.wait(lambda: self.manager.pending_uploads == 1, what="queued upload")
        self.wait(lambda: any(i["action"] == "Uploaded" and i["name"] == "My Drive/new.txt" for i in seen))
        self.assertEqual((self.cloud / "new.txt").read_text(), "data")
        self.assertEqual(len([i for i in seen if i["action"] == "Uploaded"]), 1)
        self.manager.shutdown()
        self.assertIsNone(mount.mount_entry(self.settings.mountpoint))
        self.assertEqual(self.manager.state, mount.STOPPED)

    def test_unsent_upload_survives_quit(self):
        self.up(self.manager)
        (self.drive / "late.txt").write_text("late")
        self.manager.shutdown()
        self.assertFalse((self.cloud / "late.txt").exists())
        # A shared drive appearing in between must not orphan the cached upload.
        extra = self.home / "extra"
        extra.mkdir()
        with mock.patch.object(rclone, "build_upstreams",
                               lambda *a: {"My Drive": "fake:", "Team": str(extra)}):
            self.up(self.make())
            self.wait(lambda: (self.cloud / "late.txt").exists(), what="resumed upload")

    def test_recovers_when_rclone_dies(self):
        self.up(self.manager)
        with mock.patch.object(mount, "RETRY_DELAYS", [0]):
            os.kill(self.manager._proc.processId(), signal.SIGKILL)
            self.wait(lambda: self.manager.state != mount.MOUNTED, what="crash detection")
            self.wait(lambda: self.manager.state == mount.MOUNTED, what="remount")
        self.assertEqual((self.drive / "hello.txt").read_text(), "hello")

    def test_takes_over_mount_left_by_crashed_app(self):
        self.up(self.manager)
        orphan, self.manager._proc = self.manager._proc, None  # as if the app had vanished
        self.manager._poll.stop()
        self.up(self.make())
        self.assertEqual((self.drive / "hello.txt").read_text(), "hello")
        orphan.waitForFinished(5000)

    def test_unmounts_with_open_file(self):
        self.up(self.manager)
        handle = open(self.drive / "hello.txt")
        self.manager.shutdown()
        self.assertIsNone(mount.mount_entry(self.settings.mountpoint))
        with self.assertRaises(OSError):  # the forced unmount cuts the open file off
            handle.close()

    def test_refuses_non_empty_folder(self):
        folder = Path(self.settings.mountpoint)
        folder.mkdir()
        (folder / "mine").write_text("x")
        self.manager.start()
        self.wait(lambda: self.manager.state == mount.ERROR)
        self.assertIn("not empty", self.manager.message)

    def test_restart_with_new_location(self):
        self.up(self.manager)
        old = self.settings.mountpoint
        self.settings.mountpoint = str(self.home / "Elsewhere")
        self.manager.restart()
        self.wait(lambda: mount.mount_entry(self.settings.mountpoint), what="new mount")
        self.assertIsNone(mount.mount_entry(old))


class SyncTest(IsolatedCase):
    def setUp(self):
        super().setUp()
        self.local, self.remote = self.home / "Docs", self.cloud / "docs"
        self.local.mkdir()
        self.remote.mkdir()
        self.settings.pairs.append(SyncPair(str(self.local), "fake", "docs"))
        for i in range(4):
            (self.local / f"l{i}").write_text(f"local {i}")
        (self.remote / "r").write_text("remote")
        self.manager = SyncManager(self.settings)
        self.addCleanup(self.manager.shutdown)
        self.manager.reload()
        self.folder = self.manager.folders[0]

    def run_sync(self, **kw):
        self.wait(lambda: self.manager._active is None and not self.manager._queue)
        done = []
        self.folder.finished.connect(lambda: done.append(1))
        self.manager.request(self.folder, manual=True, **kw)
        self.wait(lambda: done, what="sync")

    def names(self, folder):
        return sorted(p.name for p in folder.iterdir())

    def test_merge_then_propagate(self):
        self.run_sync()
        self.assertEqual(self.folder.state, sync.IDLE, self.folder.message)
        self.assertTrue(self.folder.pair.initialized)
        self.assertEqual(self.names(self.local), self.names(self.remote))
        self.assertEqual(len(self.names(self.local)), 5)
        (self.remote / "l0").unlink()
        (self.local / "l1").write_text("edited locally")
        self.run_sync()
        self.assertFalse((self.local / "l0").exists())
        self.assertEqual((self.remote / "l1").read_text(), "edited locally")
        backups = [p.name for p in sync.backup_root(self.folder.pair.id).rglob("*") if p.is_file()]
        self.assertEqual(backups, ["l0"])

    def mass_delete(self):
        self.run_sync()
        for name in ("l0", "l1", "l2", "r"):
            (self.remote / name).unlink()
        self.run_sync()
        self.assertEqual(self.folder.state, sync.MASS_DELETE)
        self.assertIn("in Google Drive", self.folder.message)
        self.assertEqual(len(self.names(self.local)), 5)
        self.manager.sync_all()  # must not run by itself
        self.assertEqual(self.folder.state, sync.MASS_DELETE)

    def test_mass_delete_restore(self):
        self.mass_delete()
        self.run_sync(resync=True)
        self.assertEqual(len(self.names(self.remote)), 5)

    def test_mass_delete_confirm(self):
        self.mass_delete()
        self.run_sync(force=True)
        self.assertEqual(self.names(self.local), ["l3"])

    def test_emptied_side_is_protected(self):
        self.run_sync()
        for p in self.local.iterdir():
            p.unlink()
        self.run_sync()
        self.assertEqual(self.folder.state, sync.EMPTY_SIDE, self.folder.message)
        self.assertEqual(len(self.names(self.remote)), 5)

    def test_missing_local_folder_is_not_recreated(self):
        self.run_sync()
        self.local.rename(self.home / "gone")
        self.run_sync()
        self.assertEqual(self.folder.state, sync.ERROR)
        self.assertFalse(self.local.exists())
        self.assertEqual(len(self.names(self.remote)), 5)

    def test_starts_empty_then_gets_files(self):
        for folder in (self.local, self.remote):
            for p in folder.iterdir():
                p.unlink()
        self.run_sync()
        self.assertEqual(self.folder.state, sync.IDLE, self.folder.message)
        (self.remote / "first").write_text("1")
        self.run_sync()
        self.assertEqual(self.names(self.local), ["first"])

    def test_creates_new_drive_folder_but_only_at_first(self):
        shutil.rmtree(self.remote)
        self.run_sync()
        self.assertEqual(self.folder.state, sync.IDLE, self.folder.message)
        self.assertEqual(len(self.names(self.remote)), 4)
        shutil.rmtree(self.remote)
        self.run_sync()
        self.assertNotEqual(self.folder.state, sync.IDLE)
        self.assertEqual(len(self.names(self.local)), 4)

    def test_local_changes_trigger_sync(self):
        with mock.patch.object(sync, "SETTLE_MS", 100):
            self.folder._settle.setInterval(100)
            self.run_sync()
            self.wait(lambda: self.folder.state == sync.IDLE and not self.folder._settle.isActive())
            self.spin(0.5)
            sub = self.local / "sub" / "deep"
            sub.mkdir(parents=True)
            (sub / "note").write_text("one")
            self.wait(lambda: (self.remote / "sub/deep/note").exists(), what="new nested file")
            self.wait(lambda: self.folder.state == sync.IDLE)
            self.spin(1)
            with open(sub / "note", "a") as fh:  # in-place write in a folder created later
                fh.write(" two")
            self.wait(lambda: (self.remote / "sub/deep/note").read_text() == "one two", what="in-place edit")
            runs = []
            self.folder.finished.connect(lambda: runs.append(1))
            self.spin(4)
            self.assertLessEqual(len(runs), 2, "sync keeps triggering itself")

    def test_pause_and_remove(self):
        self.manager.set_paused(True)
        self.manager.sync_all()
        self.assertEqual(self.folder.state, sync.IDLE)
        self.manager.remove(self.folder)
        self.assertEqual(Settings.load().pairs, [])
        self.assertEqual(len(self.names(self.local)), 4)


class ControllerTest(IsolatedCase):
    def test_full_app(self):
        (self.cloud / "a.txt").write_text("a")
        controller = app_module.Controller(app, self.settings)
        self.addCleanup(lambda: mount.mount_entry(self.settings.mountpoint)
                        and mount.unmount(self.settings.mountpoint))
        controller.server = app_module.listen(controller)
        self.wait(lambda: controller.mount.state == mount.MOUNTED, what="mount")
        self.wait(lambda: "used" in controller.home.storage.text(), what="quota")
        self.assertTrue(app_module.send_to_running({"command": "show"}))
        self.wait(controller.window.isVisible, what="window from second launch")
        controller.window.close()
        self.assertFalse(controller.window.isVisible())
        with mock.patch.object(app, "quit") as quit_:
            app_module.send_to_running({"command": "quit"})
            self.wait(lambda: quit_.called, what="quit")
        self.assertIsNone(mount.mount_entry(self.settings.mountpoint))
