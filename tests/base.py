"""Isolated environment: own HOME, own rclone config, and a local folder posing as Drive."""

import os
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

os.environ.setdefault("QT_QPA_PLATFORM", "offscreen")

from PyQt6.QtWidgets import QApplication  # noqa: E402

from gdrive_desktop import rclone  # noqa: E402
from gdrive_desktop.settings import Settings  # noqa: E402

app = QApplication.instance() or QApplication(["test"])
app.setQuitOnLastWindowClosed(False)


class IsolatedCase(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="gdd", ignore_cleanup_errors=True)
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name)
        self.cloud = self.home / "cloud"
        self.cloud.mkdir()
        run = self.home / "run"
        run.mkdir(mode=0o700)
        conf = self.home / "rclone.conf"
        conf.write_text(f"[fake]\ntype = alias\nremote = {self.cloud}\n")
        env = {"HOME": str(self.home), "XDG_RUNTIME_DIR": str(run), "RCLONE_CONFIG": str(conf)}
        for var, name in (("CONFIG", ".config"), ("CACHE", ".cache"), ("DATA", ".local/share"),
                          ("STATE", ".local/state")):
            env[f"XDG_{var}_HOME"] = str(self.home / name)
        for patcher in (mock.patch.dict(os.environ, env),
                        mock.patch.object(rclone, "shared_drives", lambda account: [])):
            patcher.start()
            self.addCleanup(patcher.stop)
        self.settings = Settings(account="fake", show_shared_with_me=False)

    def wait(self, condition, timeout=20, what="condition"):
        deadline = time.monotonic() + timeout
        while not condition():
            if time.monotonic() > deadline:
                self.fail(f"timed out waiting for {what}")
            app.processEvents()
            time.sleep(0.01)

    def spin(self, seconds):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            app.processEvents()
            time.sleep(0.01)
