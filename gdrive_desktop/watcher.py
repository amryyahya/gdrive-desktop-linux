"""Recursive inotify watcher.

QFileSystemWatcher is neither recursive nor does it report in-place writes for watched
directories, so this talks to inotify directly.
"""

import ctypes
import errno
import fnmatch
import logging
import os
import struct

from PyQt6.QtCore import QObject, QSocketNotifier, pyqtSignal

from .rclone import SYNC_EXCLUDES
from .tasks import run_async

log = logging.getLogger(__name__)

CLOSE_WRITE, MOVED_FROM, MOVED_TO, CREATE, DELETE = 0x8, 0x40, 0x80, 0x100, 0x200
Q_OVERFLOW, IGNORED, ONLYDIR, DONT_FOLLOW, ISDIR = 0x4000, 0x8000, 0x1000000, 0x2000000, 0x40000000
MASK = CLOSE_WRITE | MOVED_FROM | MOVED_TO | CREATE | DELETE | ONLYDIR | DONT_FOLLOW

_libc = ctypes.CDLL(None, use_errno=True)
_IGNORED_NAMES = [p for p in SYNC_EXCLUDES if "/" not in p]


class TreeWatcher(QObject):
    changed = pyqtSignal()

    def __init__(self, root: str, parent: QObject | None = None):
        super().__init__(parent)
        self._dirs: dict[int, str] = {}
        self._fd = _libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC)
        if self._fd < 0:
            log.warning("inotify unavailable; relying on periodic sync only")
            return
        self._notifier = QSocketNotifier(self._fd, QSocketNotifier.Type.Read, self)
        self._notifier.activated.connect(self._read)
        run_async(lambda: self._add_tree(root))

    def _add_tree(self, root: str) -> None:
        for path, _dirs, _files in os.walk(root):
            fd = self._fd
            if fd < 0:
                return
            wd = _libc.inotify_add_watch(fd, os.fsencode(path), MASK)
            if wd >= 0:
                self._dirs[wd] = path
            elif ctypes.get_errno() == errno.ENOSPC:
                log.warning("inotify watch limit reached; %s is only partly watched", root)
                return

    def _read(self) -> None:
        try:
            data = os.read(self._fd, 65536)
        except OSError:
            return
        offset, dirty = 0, False
        while offset < len(data):
            wd, mask, _cookie, length = struct.unpack_from("iIII", data, offset)
            offset += 16
            name = os.fsdecode(data[offset:offset + length].rstrip(b"\0"))
            offset += length
            if mask & IGNORED:
                self._dirs.pop(wd, None)
                continue
            if mask & ISDIR and mask & (CREATE | MOVED_TO) and wd in self._dirs:
                self._add_tree(os.path.join(self._dirs[wd], name))
            if mask & Q_OVERFLOW or not any(fnmatch.fnmatch(name, p) for p in _IGNORED_NAMES):
                dirty = True
        if dirty:
            self.changed.emit()

    def close(self) -> None:
        if self._fd >= 0:
            self._notifier.setEnabled(False)
            fd, self._fd = self._fd, -1
            os.close(fd)
