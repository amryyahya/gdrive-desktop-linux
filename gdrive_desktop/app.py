"""Application controller: wires accounts, mount, sync, tray, window and single-instance IPC."""

import argparse
import json
import logging
import os
import shutil
import signal
import socket
import sys
from logging.handlers import RotatingFileHandler
from pathlib import Path

from PyQt6.QtCore import QObject, QTimer, QUrl
from PyQt6.QtGui import QDesktopServices
from PyQt6.QtNetwork import QLocalServer
from PyQt6.QtWidgets import QApplication, QMenu, QMessageBox, QSystemTrayIcon

from . import APP_ID, APP_NAME, __version__, mount, paths, rclone, sync
from .mount import MountManager
from .settings import Settings
from .signin import SignIn
from .sync import SyncManager
from .tasks import run_async
from .ui.common import app_icon, status_icon
from .ui.onboarding import OnboardingPage
from .ui.pages import ActivityPage, HomePage, SettingsPage
from .ui.syncpage import SyncPage
from .ui.window import MainWindow

log = logging.getLogger(__name__)


def drive_target(path: str, settings: Settings) -> str | None:
    """rclone target for a local path inside the mount or a synced folder; "" for the mount root."""
    path = os.path.abspath(path)

    def below(base: str) -> str | None:
        rel = os.path.relpath(path, os.path.abspath(base))
        if rel == os.curdir:
            return ""
        return None if rel == os.pardir or rel.startswith(os.pardir + os.sep) else rel

    if (rel := below(settings.mountpoint)) is not None:
        if not rel:
            return ""
        top, _, rest = rel.partition(os.sep)
        base = settings.upstreams.get(top)
        return f"{base}{rest}" if base else None
    for pair in settings.pairs:
        if (rel := below(pair.local)) is not None:
            return pair.target(rel)
    return None


def set_autostart(enabled: bool) -> None:
    target = paths.autostart_file()
    if not enabled:
        target.unlink(missing_ok=True)
        return
    # Prefer the installed launcher; otherwise run this checkout directly.
    launcher = shutil.which(APP_ID)
    if launcher:
        command = f'"{launcher}"'
    else:
        root = Path(__file__).resolve().parent.parent
        command = f'env "PYTHONPATH={root}" "{sys.executable}" -m gdrive_desktop'
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(
        f"[Desktop Entry]\nType=Application\nName={APP_NAME}\nIcon={APP_ID}\n"
        f"Exec={command} --background\nX-GNOME-Autostart-enabled=true\n")


class Controller(QObject):
    def __init__(self, app: QApplication, settings: Settings):
        super().__init__()
        self.app, self.settings = app, settings
        self.mount = MountManager(settings, self)
        self.sync = SyncManager(settings, self)
        self.signin = SignIn(self)
        self._renewing = self._quitting = self._told_background = False
        self._last_error = ""

        self.onboarding = OnboardingPage(self.signin)
        self.home, self.activity = HomePage(), ActivityPage()
        self.sync_page = SyncPage(self.sync, settings)
        self.settings_page = SettingsPage(settings, paths.autostart_file().exists())
        self.window = MainWindow(self.onboarding, [
            ("Home", self.home), ("Synced folders", self.sync_page),
            ("Activity", self.activity), ("Settings", self.settings_page)])
        self._build_tray()

        self.onboarding.account_ready.connect(self.use_account)
        self.home.open_folder.connect(self.open_folder)
        self.home.retry.connect(self.mount.restart)
        self.window.hidden.connect(self._window_hidden)
        self.sync_page.folder_added.connect(self._add_pair)
        self.settings_page.remount_needed.connect(self.mount.restart)
        self.settings_page.limits_changed.connect(self.mount.apply_bwlimit)
        self.settings_page.interval_changed.connect(self.sync.reload)
        self.settings_page.autostart_toggled.connect(set_autostart)
        self.settings_page.sign_in_again.connect(self._renew)
        self.settings_page.sign_out.connect(self._sign_out)
        self.signin.succeeded.connect(self._renewed)
        self.signin.failed.connect(self._renew_failed)
        self.mount.state_changed.connect(self._mount_changed)
        self.mount.activity.connect(self.activity.add)
        self.mount.progress.connect(self._progress)
        self.sync.activity.connect(self.activity.add)
        self.sync.changed.connect(self._refresh_tray)
        self.sync.attention.connect(lambda name, msg: self.notify(f"{name} needs your attention", msg))

        self._transferring = False
        self._quota = QTimer(self, interval=10 * 60_000)
        self._quota.timeout.connect(self._load_quota)
        self._load_account()

    # --- tray ---

    def _build_tray(self) -> None:
        self._icons = {name: status_icon(name) for name in ("ok", "busy", "paused", "error")}
        self.tray = QSystemTrayIcon(self._icons["paused"], self)
        menu = QMenu()
        self._status_action = menu.addAction("")
        self._status_action.setEnabled(False)
        menu.addSeparator()
        self._open_action = menu.addAction("Open Drive folder", self.open_folder)
        menu.addAction("Show window", self.window.present)
        menu.addSeparator()
        self._sync_action = menu.addAction("Sync folders now", lambda: self.sync.sync_all(manual=True))
        self._pause_action = menu.addAction(
            "", lambda: self.sync.set_paused(not self.settings.sync_paused))
        menu.addSeparator()
        menu.addAction("Quit", self.quit)
        self._menu = menu
        self.tray.setContextMenu(menu)
        self.tray.activated.connect(self._tray_clicked)
        self.tray.show()

    def _tray_clicked(self, reason) -> None:
        if reason == QSystemTrayIcon.ActivationReason.Trigger:
            if self.window.isVisible():
                self.window.hide()
            else:
                self.window.present()

    def _refresh_tray(self) -> None:
        states = {f.state for f in self.sync.folders}
        if not self.settings.account:
            badge, text = "paused", "Not signed in"
        elif self.mount.state == mount.ERROR:
            badge, text = "error", self.mount.message
        elif states & (sync.ATTENTION | {sync.ERROR}):
            badge, text = "error", "A synced folder needs attention"
        elif self.mount.state in (mount.STARTING, mount.STOPPING):
            badge, text = "busy", self.mount.message
        elif self._transferring or sync.SYNCING in states:
            badge, text = "busy", "Syncing…"
        elif self.settings.sync_paused and self.sync.folders:
            badge, text = "paused", "Folder sync is paused"
        elif self.mount.state == mount.MOUNTED:
            badge, text = "ok", "Up to date"
        else:
            badge, text = "paused", "Disconnected"
        self.tray.setIcon(self._icons[badge])
        self.tray.setToolTip(f"{APP_NAME} — {text}")
        self._status_action.setText(text if len(text) < 70 else text[:67] + "…")
        self._open_action.setEnabled(self.mount.state == mount.MOUNTED)
        self._sync_action.setEnabled(bool(self.sync.folders))
        self._pause_action.setText("Resume folder sync" if self.settings.sync_paused else "Pause folder sync")
        self._pause_action.setEnabled(bool(self.sync.folders))

    def notify(self, title: str, text: str) -> None:
        if self.settings.notifications:
            self.tray.showMessage(title, text, app_icon())

    def _window_hidden(self) -> None:
        if not self._told_background and not self._quitting:
            self._told_background = True
            if QSystemTrayIcon.isSystemTrayAvailable():
                self.notify(APP_NAME, "Still running in the system tray.")
            else:
                self.notify(APP_NAME, f"Still running. Open {APP_NAME} again to show the window.")

    # --- account ---

    def _load_account(self) -> None:
        signed_in = bool(self.settings.account)
        self.window.show_onboarding(not signed_in)
        self.settings_page.refresh()
        self.home.set_status(self.mount.state, self.mount.message, self.settings.mountpoint)
        self.sync.reload()
        self._refresh_tray()
        if signed_in:
            self.mount.start()
            self._quota.start()
            self._load_quota()
            QTimer.singleShot(2000, self.sync.sync_all)
        else:
            self._quota.stop()
            self.onboarding.refresh()

    def use_account(self, name: str, created: bool) -> None:
        self.settings.account, self.settings.account_created_by_app = name, created
        self.settings.save()
        self._load_account()

    def _load_quota(self) -> None:
        account = self.settings.account
        run_async(lambda: rclone.about(account),
                  lambda info: self.home.set_storage(info) if account == self.settings.account else None)

    def _renew(self) -> None:
        if self.signin.running:
            self.signin.cancel()
        self._renewing = True
        self.settings_page.account.setText("Continue in your browser…")
        self.signin.start(self.settings.account, renew=True)

    def _renewed(self, _name: str) -> None:
        if self._renewing:
            self._renewing = False
            self.settings_page.refresh()
            self.mount.restart()
            self._load_quota()

    def _renew_failed(self, message: str) -> None:
        if self._renewing:
            self._renewing = False
            self.settings_page.refresh()
            QMessageBox.warning(self.window, "Sign-in failed", message)

    def _sign_out(self) -> None:
        account, created = self.settings.account, self.settings.account_created_by_app
        text = "The Drive folder will be disconnected and folder sync will stop. No files are deleted."
        if created:
            text += "\n\nThe saved Google sign-in will be removed from this computer."
        else:
            text += f"\n\nThe rclone account “{account}” stays available to rclone."
        if self.mount.pending_uploads:
            text += (f"\n\n{self.mount.pending_uploads} file(s) are still waiting to upload. They stay in the "
                     f"cache and only upload if you connect “{account}” again.")
        answer = QMessageBox.question(
            self.window, "Disconnect account?", text,
            QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.Cancel, QMessageBox.StandardButton.Cancel)
        if answer != QMessageBox.StandardButton.Yes:
            return
        self.signin.cancel()
        self._renewing = False

        def stopped() -> None:
            def cleanup() -> None:
                rclone.delete_remote(rclone.mount_remote(account))
                if created:
                    rclone.delete_remote(account)

            self.settings.upstreams = {}
            run_async(cleanup, lambda _: self.use_account("", False), lambda _: self.use_account("", False))

        self.mount.stop(then=stopped)

    # --- events ---

    def _mount_changed(self, state: str, message: str) -> None:
        self.home.set_status(state, message, self.settings.mountpoint)
        if state == mount.ERROR and message != self._last_error:
            self._last_error = message
            self.notify("Google Drive is not connected", message)
        elif state == mount.MOUNTED:
            self._last_error = ""
        self._refresh_tray()

    def _progress(self, running: list, queue: list) -> None:
        self.home.set_transfers(running, queue)
        busy = bool(running or queue)
        if busy != self._transferring:
            self._transferring = busy
            self._refresh_tray()

    def _add_pair(self, pair) -> None:
        self.settings.pairs.append(pair)
        self.settings.save()
        self.sync.reload()
        for folder in self.sync.folders:
            if folder.pair is pair:
                self.sync.request(folder, manual=True)

    def open_folder(self) -> None:
        QDesktopServices.openUrl(QUrl.fromLocalFile(self.settings.mountpoint))

    # --- commands from the file manager and second launches ---

    def handle(self, message: dict) -> None:
        command = message.get("command")
        if command == "show":
            self.window.present()
        elif command == "quit":
            self.quit(ask=False)
        elif command in ("open-web", "copy-link"):
            self._web(command, str(message.get("path", "")))

    def _web(self, command: str, path: str) -> None:
        target = drive_target(path, self.settings)
        if target is None:
            self.notify("Not in Google Drive", f"{path} is not in your Drive folder or a synced folder.")
            return

        def done(url: str) -> None:
            if command == "open-web":
                QDesktopServices.openUrl(QUrl(url))
            else:
                self.app.clipboard().setText(url)
                self.notify("Link copied", "Only people who already have access can open it.")

        if not target:
            done("https://drive.google.com")
        else:
            run_async(lambda: rclone.web_url(target), done, lambda e: self.notify("Can't get the link", str(e)))

    # --- quitting ---

    def quit(self, ask: bool = True) -> None:
        if self._quitting:
            return
        if ask and self.mount.pending_uploads:
            answer = QMessageBox.question(
                self.window, "Uploads are not finished",
                f"{self.mount.pending_uploads} file(s) are still waiting to upload. If you quit now, they will "
                "upload the next time the app runs.\n\nQuit anyway?",
                QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.No, QMessageBox.StandardButton.No)
            if answer != QMessageBox.StandardButton.Yes:
                return
        self._quitting = True
        self.tray.hide()
        self.window.hide()
        self.signin.cancel()
        self.sync.shutdown()
        self.mount.shutdown()
        self.app.quit()


# --- single instance ------------------------------------------------------

def _ipc_path() -> Path:
    return paths.runtime_dir() / "app.sock"


def send_to_running(message: dict) -> bool:
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(3)
        try:
            sock.connect(str(_ipc_path()))
            sock.sendall(json.dumps(message).encode() + b"\n")
            return True
        except OSError:
            return False


def listen(controller: Controller) -> QLocalServer:
    path = str(_ipc_path())
    QLocalServer.removeServer(path)
    server = QLocalServer(controller)

    def accept() -> None:
        while connection := server.nextPendingConnection():
            def read(conn=connection) -> None:
                while conn.canReadLine():
                    try:
                        message = json.loads(bytes(conn.readLine()))
                    except ValueError:
                        continue
                    if isinstance(message, dict):
                        controller.handle(message)

            connection.readyRead.connect(read)
            connection.disconnected.connect(connection.deleteLater)
            read()

    server.newConnection.connect(accept)
    if not server.listen(path):
        log.warning("single-instance socket unavailable: %s", server.errorString())
    return server


def _setup_logging(verbose: bool) -> None:
    paths.state_dir().mkdir(parents=True, exist_ok=True)
    handlers: list[logging.Handler] = [
        RotatingFileHandler(paths.state_dir() / "app.log", maxBytes=1_000_000, backupCount=2)]
    if verbose:
        handlers.append(logging.StreamHandler())
    logging.basicConfig(level=logging.INFO, handlers=handlers,
                        format="%(asctime)s %(levelname)s %(name)s: %(message)s")


def _check_requirements() -> str | None:
    if not rclone.binary():
        return "rclone is not installed. Install it with your package manager, e.g. “sudo dnf install rclone”."
    if not shutil.which("fusermount3"):
        return "FUSE 3 is not installed. Install the “fuse3” package."
    try:
        found = rclone.version()
    except rclone.RcloneError as exc:
        return str(exc)
    if found < rclone.MIN_VERSION:
        return "rclone {}.{} is too old; {}.{} or newer is needed.".format(*found, *rclone.MIN_VERSION)
    return None


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog=APP_ID, description="Unofficial Google Drive client for Linux")
    parser.add_argument("--version", action="version", version=__version__)
    parser.add_argument("--background", action="store_true", help="start without showing the window")
    parser.add_argument("--verbose", action="store_true", help="also log to the terminal")
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--open-web", metavar="PATH", help="open a Drive file in the browser")
    group.add_argument("--copy-link", metavar="PATH", help="copy the web address of a Drive file")
    group.add_argument("--quit", action="store_true", help="stop the running app")
    args = parser.parse_args(argv)

    if args.open_web or args.copy_link:
        command = "open-web" if args.open_web else "copy-link"
        if send_to_running({"command": command, "path": os.path.abspath(args.open_web or args.copy_link)}):
            return 0
        print(f"{APP_NAME} is not running", file=sys.stderr)
        return 1
    if args.quit:
        return 0 if send_to_running({"command": "quit"}) else 1
    if send_to_running({"command": "none" if args.background else "show"}):
        return 0

    _setup_logging(args.verbose)
    app = QApplication(sys.argv[:1])
    app.setApplicationName(APP_ID)
    app.setApplicationDisplayName(APP_NAME)
    app.setDesktopFileName(APP_ID)
    app.setWindowIcon(app_icon())
    app.setQuitOnLastWindowClosed(False)

    if problem := _check_requirements():
        QMessageBox.critical(None, APP_NAME, problem)
        return 1

    controller = Controller(app, Settings.load())
    controller.server = listen(controller)

    # Log-out and Ctrl+C: unmount cleanly. The timer lets Python run signal handlers.
    for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(sig, lambda *_: QTimer.singleShot(0, lambda: controller.quit(ask=False)))
    tick = QTimer(interval=500)
    tick.timeout.connect(lambda: None)
    tick.start()

    if not args.background or not controller.settings.account:
        controller.window.present()
    return app.exec()
