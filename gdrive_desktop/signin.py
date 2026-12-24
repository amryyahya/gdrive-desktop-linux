"""Google sign-in, delegated to rclone's OAuth flow.

Driven over rclone's RC socket rather than its command line, so that the client secret
never shows up in the process list.
"""

import re
import time

from PyQt6.QtCore import QObject, QProcess, pyqtSignal

from . import paths, rclone
from .tasks import run_async

NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_-]*$")


class SignIn(QObject):
    succeeded = pyqtSignal(str)
    failed = pyqtSignal(str)
    link = pyqtSignal(str)  # fallback address if no browser opened

    def __init__(self, parent: QObject | None = None):
        super().__init__(parent)
        self._proc: QProcess | None = None
        self._name, self._new, self._stderr = "", True, ""

    @property
    def running(self) -> bool:
        return self._proc is not None

    def start(self, name: str, client_id: str = "", client_secret: str = "", *, renew: bool = False) -> None:
        if self.running:
            return
        self._name, self._new, self._stderr = name, not renew, ""
        sock = paths.runtime_dir() / "signin.sock"
        sock.unlink(missing_ok=True)
        proc = QProcess(self)
        self._proc = proc
        proc.readyReadStandardError.connect(lambda: self._read(proc))
        proc.setStandardOutputFile(QProcess.nullDevice())
        proc.start(rclone.binary() or "rclone",
                   ["rcd", "--rc-addr", f"unix://{sock}", "--rc-no-auth", "--ask-password=false"])

        parameters = {}
        if client_id:
            parameters |= {"client_id": client_id, "client_secret": client_secret}
        if renew:
            parameters["config_refresh_token"] = "true"
        else:
            parameters["scope"] = "drive"

        def work() -> None:
            deadline = time.monotonic() + 10
            while not sock.exists():
                if time.monotonic() > deadline:
                    raise rclone.RcloneError("rclone did not start")
                time.sleep(0.05)
            if renew:
                rclone.rc(sock, "config/update", {"name": name, "parameters": parameters}, timeout=None)
            else:
                if name in rclone.remote_names():
                    raise FileExistsError(f"An rclone remote named “{name}” already exists.")
                rclone.rc(sock, "config/create", {"name": name, "type": "drive", "parameters": parameters},
                          timeout=None)
            if name not in {a.name for a in rclone.accounts()}:
                raise rclone.RcloneError("Google sign-in was not completed")

        run_async(work, lambda _: self._end(proc, None), lambda exc: self._end(proc, exc))

    def _read(self, proc: QProcess) -> None:
        self._stderr += bytes(proc.readAllStandardError()).decode(errors="replace")
        if match := re.search(r"http://127\.0\.0\.1:\d+/auth\?state=\S+", self._stderr):
            self.link.emit(match[0].rstrip('"'))
            self._stderr = ""

    def _end(self, proc: QProcess, error: Exception | None) -> None:
        if proc is not self._proc:
            return
        self._stop()
        if error is None:
            self.succeeded.emit(self._name)
            return
        if not isinstance(error, FileExistsError):
            self._discard()
        self.failed.emit(str(error))

    def _stop(self) -> None:
        proc, self._proc = self._proc, None
        if proc:
            proc.kill()
            proc.waitForFinished(2000)
            proc.deleteLater()

    def _discard(self) -> None:
        """rclone saves the remote before the browser step; drop it if that never finished."""
        name = self._name
        if not self._new or not name:
            return

        def work() -> None:
            if name in rclone.remote_names() and name not in {a.name for a in rclone.accounts()}:
                rclone.delete_remote(name)

        run_async(work)

    def cancel(self) -> None:
        if self.running:
            self._stop()
            self._discard()
