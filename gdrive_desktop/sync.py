"""Two-way folder sync built on `rclone bisync`."""

import json
import logging
import os
import shutil
import time
from datetime import date, timedelta
from pathlib import Path

from PyQt6.QtCore import QObject, QProcess, QTimer, pyqtSignal

from . import paths, rclone
from .settings import Settings, SyncPair
from .watcher import TreeWatcher

log = logging.getLogger(__name__)

IDLE, QUEUED, SYNCING, ERROR = "idle", "queued", "syncing", "error"
# States that wait for a decision by the user; nothing runs automatically.
MASS_DELETE, EMPTY_SIDE, NEEDS_MERGE = "mass-delete", "empty-side", "needs-merge"
ATTENTION = {MASS_DELETE, EMPTY_SIDE, NEEDS_MERGE}

BACKUP_DAYS = 30
SETTLE_MS = 3000


def backup_root(pair_id: str) -> Path:
    """Where local files go when a sync deletes or replaces them."""
    return paths.data_dir() / "backups" / pair_id


def prune_backups(pair_id: str, today: date) -> None:
    root = backup_root(pair_id)
    if not root.is_dir():
        return
    limit = today - timedelta(days=BACKUP_DAYS)
    for entry in root.iterdir():
        try:
            if date.fromisoformat(entry.name) < limit:
                shutil.rmtree(entry, ignore_errors=True)
        except ValueError:
            continue


def contains_files(folder: str) -> bool:
    return any(files for _path, _dirs, files in os.walk(folder))


def check_local_folder(local: str, settings: Settings) -> str | None:
    """Reason why this folder can't be synced, or None."""
    path = Path(local).resolve()
    if not path.is_dir():
        return "That folder doesn't exist."
    if path == Path.home() or path in Path.home().parents:
        return "Choose a folder inside your home folder, not the home folder itself."

    def overlaps(other: str | Path) -> bool:
        o = Path(os.path.abspath(other))
        return path == o or o in path.parents or path in o.parents

    if overlaps(settings.mountpoint):
        return "That folder overlaps the mounted Google Drive folder."
    if any(overlaps(d) for d in (paths.state_dir(), paths.data_dir(), paths.cache_dir(), paths.config_dir())):
        return "That folder contains this app's own data."
    for pair in settings.pairs:
        if overlaps(pair.local):
            return f"That folder overlaps {pair.local}, which is already synced."
    return None


def check_remote_folder(account: str, remote_path: str, settings: Settings) -> str | None:
    def parts(p: str) -> list[str]:
        return [x for x in p.split("/") if x]

    new = parts(remote_path)
    for pair in settings.pairs:
        old = parts(pair.remote_path)
        n = min(len(old), len(new))
        if pair.remote == account and not pair.computer_id and old[:n] == new[:n]:
            return f"That Drive folder overlaps “{pair.remote_path or 'My Drive'}”, which is already synced."
    return None


def classify(log_text: str) -> tuple[str, str]:
    """Map a failed bisync run to a state and a message."""
    low = log_text.lower()
    if "too many deletes" in low:
        side = "in Google Drive" if "path2" in low.split("too many deletes", 1)[1][:80] else "on this computer"
        return MASS_DELETE, f"More than half of the files were deleted {side}. Nothing has been changed yet."
    if "empty current path" in low:
        side = "Google Drive" if "empty current path2" in low else "local"
        return EMPTY_SIDE, f"The {side} folder is suddenly empty. Sync stopped to protect your files."
    if "must run --resync" in low or "empty prior path" in low:
        return NEEDS_MERGE, "The sync history is unusable. Merge both sides to continue; no files are deleted."
    return ERROR, rclone.friendly_error(rclone.clean_error(log_text))


class FolderSync(QObject):
    """State of one synced folder. SyncManager decides when it runs."""

    changed = pyqtSignal()
    activity = pyqtSignal(list)
    finished = pyqtSignal()
    due = pyqtSignal()

    def __init__(self, pair: SyncPair, settings: Settings, parent: QObject | None = None):
        super().__init__(parent)
        self.pair, self.settings = pair, settings
        self.state, self.message = IDLE, ""
        self.force = self.resync = False
        self._dirty = False
        self._proc: QProcess | None = None
        self._buffer = b""
        self._errors: list[str] = []
        self._cancelled = False
        self._next_args: list[str] | None = None
        self._settle = QTimer(self, singleShot=True, interval=SETTLE_MS)
        self._settle.timeout.connect(self.due)
        self.watcher = TreeWatcher(pair.local, self)
        self.watcher.changed.connect(self._local_change)

    def set_state(self, state: str, message: str = "") -> None:
        if (state, message) != (self.state, self.message):
            self.state, self.message = state, message
            self.changed.emit()

    def _local_change(self) -> None:
        if self.state == SYNCING:
            self._dirty = True  # possibly our own writes; one quick extra pass settles it
        elif self.state == IDLE:  # after errors, wait for the regular interval
            self._settle.start()

    def run(self) -> None:
        # Never recreate a missing folder: it may be on a disk that isn't mounted, and an
        # empty stand-in would look as if every file had been deleted.
        if not os.path.isdir(self.pair.local):
            self.set_state(ERROR, f"{self.pair.local} is missing.")
            self.finished.emit()
            return
        self._settle.stop()
        self._dirty = self._cancelled = False
        self._buffer, self._errors = b"", []
        today = date.today()
        prune_backups(self.pair.id, today)
        backup = backup_root(self.pair.id) / today.isoformat()
        (paths.state_dir() / "sync" / self.pair.id).mkdir(parents=True, exist_ok=True)
        args = rclone.bisync_args(self.pair, self.settings, backup,
                                  resync=self.resync or not self.pair.initialized, force=self.force)
        self.force = self.resync = False
        self.set_state(SYNCING, "Syncing…")
        if self.pair.initialized:
            self._spawn(args)
        else:
            # The Drive folder may be new. Later on it must not be created here: a folder
            # that vanished has to stop the sync, not look empty.
            self._spawn(rclone.mkdir_args(self.pair), then=args)

    def _spawn(self, args: list[str], then: list[str] | None = None) -> None:
        self._next_args = then
        proc = QProcess(self)
        self._proc = proc
        proc.readyReadStandardError.connect(self._read)
        proc.finished.connect(lambda code, _s: self._done(code))
        proc.errorOccurred.connect(
            lambda err: self._done(-1) if err == QProcess.ProcessError.FailedToStart else None)
        proc.setStandardOutputFile(QProcess.nullDevice())
        proc.start(rclone.binary() or "rclone", args)

    def _read(self) -> None:
        if not self._proc:
            return
        self._buffer += bytes(self._proc.readAllStandardError())
        *lines, self._buffer = self._buffer.split(b"\n")
        items = []
        for line in lines:
            try:
                entry = json.loads(line)
            except ValueError:
                self._errors.append(line.decode(errors="replace"))
                continue
            msg, name = entry.get("msg", ""), entry.get("object")
            if entry.get("level") in ("error", "critical", "notice", "warning"):
                self._errors.append(msg)
                log.info("bisync %s: %s %s", self.pair.id, name or "", msg.strip())
            action = None
            if msg.startswith("Copied"):
                action = "Synced"
            elif msg == "Deleted" or msg.startswith("Moved into backup dir"):
                action = "Removed"
            if action and name:
                items.append({"name": f"{Path(self.pair.local).name}/{name}", "size": entry.get("size", 0),
                              "error": "", "action": action})
        if items:
            self.activity.emit(items)

    def _done(self, code: int) -> None:
        proc = self._proc
        if proc is None:
            return
        self._read()
        self._proc = None
        proc.deleteLater()
        if code == 0 and self._next_args and not self._cancelled:
            self._spawn(self._next_args)
            return
        if self._cancelled:
            self.set_state(IDLE)
        elif code == 0:
            # An empty listing can't serve as a baseline, so keep merging until there
            # is at least one file.
            self.pair.initialized = contains_files(self.pair.local)
            self.pair.last_success = time.time()
            self.settings.save()
            self.set_state(IDLE)
            if self._dirty:
                self._settle.start()
        else:
            self.set_state(*classify("\n".join(self._errors)))
        self.changed.emit()  # last_success changed even if the state did not
        self.finished.emit()

    def cancel(self) -> None:
        self._settle.stop()
        if self._proc:
            self._cancelled = True
            self._proc.terminate()

    def shutdown(self) -> None:
        proc = self._proc
        self.cancel()
        if proc and not proc.waitForFinished(8000):
            proc.kill()
            proc.waitForFinished(2000)
        self.watcher.close()


class SyncManager(QObject):
    changed = pyqtSignal()
    activity = pyqtSignal(list)
    attention = pyqtSignal(str, str)  # folder name, message

    def __init__(self, settings: Settings, parent: QObject | None = None):
        super().__init__(parent)
        self.settings = settings
        self.folders: list[FolderSync] = []
        self._queue: list[FolderSync] = []
        self._active: FolderSync | None = None
        self._timer = QTimer(self)
        self._timer.timeout.connect(self.sync_all)

    def reload(self) -> None:
        """Match running folders to the settings (after account or folder changes)."""
        wanted = {p.id: p for p in self.settings.pairs if p.remote == self.settings.account}
        for folder in [f for f in self.folders if f.pair.id not in wanted]:
            self._drop(folder)
        known = {f.pair.id for f in self.folders}
        for pair in wanted.values():
            if pair.id not in known:
                folder = FolderSync(pair, self.settings, self)
                folder.changed.connect(self.changed)
                folder.activity.connect(self.activity)
                folder.due.connect(lambda f=folder: self.request(f))
                folder.finished.connect(lambda f=folder: self._finished(f))
                self.folders.append(folder)
        self._timer.start(max(1, self.settings.sync_interval_min) * 60_000)
        self.changed.emit()

    def _drop(self, folder: FolderSync) -> None:
        self.folders.remove(folder)
        if folder in self._queue:
            self._queue.remove(folder)
        folder.shutdown()
        if self._active is folder:
            self._active = None
        folder.deleteLater()
        self._next()

    def remove(self, folder: FolderSync) -> None:
        """Stop syncing. Files stay on both sides."""
        self.settings.pairs = [p for p in self.settings.pairs if p.id != folder.pair.id]
        self.settings.save()
        self._drop(folder)
        shutil.rmtree(paths.state_dir() / "sync" / folder.pair.id, ignore_errors=True)
        self.changed.emit()

    def request(self, folder: FolderSync, *, manual: bool = False, force: bool = False,
                resync: bool = False) -> None:
        if self.settings.sync_paused and not (manual or force or resync):
            return
        if folder.state in ATTENTION and not (force or resync):
            return
        folder.force |= force
        folder.resync |= resync
        if folder is self._active or folder in self._queue:
            return
        folder.set_state(QUEUED, "Waiting…")
        self._queue.append(folder)
        self._next()

    def sync_all(self, manual: bool = False) -> None:
        for folder in self.folders:
            self.request(folder, manual=manual)

    def set_paused(self, paused: bool) -> None:
        self.settings.sync_paused = paused
        self.settings.save()
        if paused:
            for folder in self._queue:
                folder.set_state(IDLE)
            self._queue.clear()
            if self._active:
                self._active.cancel()
        else:
            self.sync_all()
        self.changed.emit()

    def _next(self) -> None:
        # One at a time, to stay within Google's per-user request quota.
        if self._active is None and self._queue:
            self._active = self._queue.pop(0)
            self._active.run()

    def _finished(self, folder: FolderSync) -> None:
        if folder.state in ATTENTION:
            self.attention.emit(Path(folder.pair.local).name, folder.message)
        if self._active is folder:
            self._active = None
        # Deferred, so that a chain of folders failing instantly can't recurse.
        QTimer.singleShot(0, self._next)

    def shutdown(self) -> None:
        self._timer.stop()
        self._queue.clear()
        for folder in self.folders:
            folder.shutdown()
