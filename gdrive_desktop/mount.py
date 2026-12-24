"""Keeps the Drive mounted: starts rclone, watches it, restarts it, reports activity."""

import json
import logging
import os
import re
import subprocess
import time
from pathlib import Path

from PyQt6.QtCore import QObject, QProcess, QTimer, pyqtSignal

from . import rclone
from .settings import Settings
from .tasks import run_async

log = logging.getLogger(__name__)

STOPPED, STARTING, MOUNTED, STOPPING, ERROR = "stopped", "starting", "mounted", "stopping", "error"
RETRY_DELAYS = [5, 15, 30, 60, 120]


def mount_entry(path: str) -> tuple[str, str] | None:
    """(device, fstype) if something is mounted exactly at path. Never touches the path
    itself, which would hang or fail on a dead FUSE mount."""
    want, found = os.path.abspath(path), None
    with open("/proc/self/mounts") as fh:
        for line in fh:
            device, target, fstype = (
                re.sub(r"\\([0-7]{3})", lambda m: chr(int(m[1], 8)), part) for part in line.split()[:3]
            )
            if target == want:
                found = device, fstype
    return found


def unmount(path: str) -> None:
    subprocess.run(["fusermount3", "-u", "-z", path], capture_output=True, timeout=10)


class MountManager(QObject):
    state_changed = pyqtSignal(str, str)  # state, message
    activity = pyqtSignal(list)  # newly finished transfers
    progress = pyqtSignal(list, list)  # running transfers, upload queue

    def __init__(self, settings: Settings, parent: QObject | None = None):
        super().__init__(parent)
        self.settings = settings
        self.state, self.message = STOPPED, ""
        self.pending_uploads = 0
        self._proc: QProcess | None = None
        self._mountpoint = settings.mountpoint  # as used by the running process
        self._generation = 0  # invalidates callbacks of superseded starts
        self._after_stop: list = []
        self._stderr = ""
        self._failures = 0
        self._polling = False
        self._seen: set = set()
        self._ready = QTimer(self, interval=250)
        self._ready.timeout.connect(self._check_ready)
        self._poll = QTimer(self, interval=1500)
        self._poll.timeout.connect(self._poll_status)
        self._retry = QTimer(self, singleShot=True)
        self._retry.timeout.connect(self.start)

    def _set(self, state: str, message: str = "") -> None:
        if (state, message) != (self.state, self.message):
            log.info("mount: %s %s", state, message)
            self.state, self.message = state, message
            self.state_changed.emit(state, message)

    # --- starting ---

    def start(self) -> None:
        if not self.settings.account or self.state in (STARTING, MOUNTED, STOPPING):
            return
        self._retry.stop()
        self._generation += 1
        generation = self._generation
        self._mountpoint = self.settings.mountpoint
        self._set(STARTING, "Connecting to Google Drive…")

        def current(fn):
            return lambda value: fn(value) if generation == self._generation else None

        run_async(self._prepare, current(self._launch), current(lambda e: self._fail(str(e))))

    def _prepare(self) -> dict[str, str]:
        """Worker thread: clean up leftovers and write the helper remote."""
        s, path = self.settings, self._mountpoint
        remote = rclone.mount_remote(s.account)
        if entry := mount_entry(path):
            if entry[1] != "fuse.rclone" or not entry[0].startswith(remote):
                raise rclone.RcloneError(f"{path} is already used by another mount ({entry[0]})")
            # Left behind by a crash of this app. Unsent uploads resume from the cache.
            try:
                rclone.rc(rclone.mount_socket(), "core/quit")
            except rclone.RcloneError:
                pass
            deadline = time.monotonic() + 5
            while mount_entry(path) and time.monotonic() < deadline:
                time.sleep(0.1)
            if mount_entry(path):
                unmount(path)
        rclone.mount_socket().unlink(missing_ok=True)
        folder = Path(path)
        folder.mkdir(parents=True, exist_ok=True)
        if any(folder.iterdir()):
            raise rclone.RcloneError(f"{path} is not empty. Choose an empty folder in Settings.")
        drives = rclone.shared_drives(s.account) if s.show_shared_drives else []
        upstreams = rclone.build_upstreams(s.account, s.show_shared_with_me, drives)
        rclone.save_mount_remote(s.account, upstreams)
        return upstreams

    def _launch(self, upstreams: dict[str, str]) -> None:
        self.settings.upstreams = upstreams
        self.settings.save()
        self._stderr = ""
        self._seen.clear()
        proc = QProcess(self)
        self._proc = proc
        proc.readyReadStandardError.connect(lambda: self._read_log(proc))
        proc.finished.connect(lambda *_: self._finished(proc))
        proc.errorOccurred.connect(
            lambda err: self._finished(proc) if err == QProcess.ProcessError.FailedToStart else None)
        proc.setStandardOutputFile(QProcess.nullDevice())
        proc.start(rclone.binary() or "rclone", rclone.mount_args(self.settings))
        self._ready.start()

    def _check_ready(self) -> None:
        if mount_entry(self._mountpoint):
            self._ready.stop()
            self._failures = 0
            self._poll.start()
            self._set(MOUNTED, "")

    def _read_log(self, proc: QProcess) -> None:
        text = bytes(proc.readAllStandardError()).decode(errors="replace")
        self._stderr = (self._stderr + text)[-8000:]
        for line in text.splitlines():
            try:
                entry = json.loads(line)
            except ValueError:
                continue
            log.info("rclone mount: %s %s", entry.get("object", ""), entry.get("msg", ""))

    # --- stopping ---

    def _finished(self, proc: QProcess) -> None:
        if proc is not self._proc:
            return
        self._proc = None
        proc.deleteLater()
        self._ready.stop()
        self._poll.stop()
        self.pending_uploads = 0
        self.progress.emit([], [])
        if mount_entry(self._mountpoint):  # e.g. a file was open, so rclone couldn't unmount
            unmount(self._mountpoint)
        if self.state == STOPPING:
            self._stopped()
        else:
            self._fail(rclone.friendly_error(rclone.clean_error(self._stderr)))

    def _fail(self, message: str) -> None:
        delay = RETRY_DELAYS[min(self._failures, len(RETRY_DELAYS) - 1)]
        self._failures += 1
        self._retry.start(delay * 1000)
        self._set(ERROR, message)

    def _stopped(self) -> None:
        self._set(STOPPED)
        callbacks, self._after_stop = self._after_stop, []
        for callback in callbacks:
            callback()

    def stop(self, then=None) -> None:
        if then:
            self._after_stop.append(then)
        self._retry.stop()
        self._generation += 1
        if self._proc is None:
            self._stopped()
        elif self.state != STOPPING:
            self._set(STOPPING, "Disconnecting…")
            proc = self._proc
            proc.terminate()
            QTimer.singleShot(15000, lambda: proc.kill() if proc is self._proc else None)

    def restart(self) -> None:
        self._failures = 0
        self.stop(then=self.start)

    def shutdown(self) -> None:
        """Blocking stop, used when the application exits."""
        self._after_stop.clear()
        proc = self._proc
        self.stop()
        if proc and self._proc is proc and not proc.waitForFinished(15000):
            proc.kill()
            proc.waitForFinished(2000)

    # --- monitoring ---

    def apply_bwlimit(self) -> None:
        if self.state == MOUNTED:
            limit = self.settings.bwlimit()
            run_async(lambda: rclone.rc(rclone.mount_socket(), "core/bwlimit", {"rate": limit}))

    def _poll_status(self) -> None:
        if self._polling:
            return
        self._polling = True
        sock, generation = rclone.mount_socket(), self._generation

        def fetch():
            return (generation,) + tuple(
                rclone.rc(sock, c) for c in ("core/stats", "vfs/queue", "core/transferred"))

        def failed(_exc):
            self._polling = False

        run_async(fetch, self._polled, failed)

    def _polled(self, result: tuple) -> None:
        self._polling = False
        generation, stats, queue, done = result
        if generation != self._generation or self.state != MOUNTED:
            return
        queue = queue.get("queue") or []
        self.pending_uploads = len(queue)
        self.progress.emit(stats.get("transferring") or [], queue)
        fresh, seen = [], set()
        for item in done.get("transferred") or []:
            key = item["name"], item["completed_at"]
            seen.add(key)
            if key not in self._seen and not item.get("checked"):
                fresh.append({
                    "name": item["name"], "size": item.get("size", 0), "error": item.get("error", ""),
                    "action": "Uploaded" if item.get("dstFs") else "Downloaded",
                })
        self._seen = seen  # rclone only reports the most recent ones, so this stays small
        if fresh:
            self.activity.emit(fresh)
