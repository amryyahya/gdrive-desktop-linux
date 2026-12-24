"""Home, Activity and Settings pages."""

import time
from pathlib import Path

from PyQt6.QtCore import Qt, QUrl, pyqtSignal
from PyQt6.QtGui import QDesktopServices
from PyQt6.QtWidgets import (QCheckBox, QDoubleSpinBox, QFileDialog, QFormLayout, QHBoxLayout,
                             QLineEdit, QListWidget, QListWidgetItem, QProgressBar, QPushButton,
                             QScrollArea, QSpinBox, QWidget)

from .. import mount
from .common import AMBER, BLUE, GREEN, GREY, RED, Card, Dot, human_size, label, page_layout


class HomePage(QWidget):
    open_folder = pyqtSignal()
    retry = pyqtSignal()

    def __init__(self):
        super().__init__()
        layout = page_layout(self, "Google Drive")
        card = Card()
        row = QHBoxLayout()
        self.dot = Dot()
        self.title = label(bold=True, size=1.15)
        row.addWidget(self.dot)
        row.addWidget(self.title, 1)
        card.body.addLayout(row)
        self.detail = label(dim=True)
        card.body.addWidget(self.detail)
        row = QHBoxLayout()
        self.open_button = QPushButton("Open folder")
        self.open_button.clicked.connect(self.open_folder)
        web = QPushButton("Open drive.google.com")
        web.clicked.connect(lambda: QDesktopServices.openUrl(QUrl("https://drive.google.com")))
        self.retry_button = QPushButton("Try again")
        self.retry_button.clicked.connect(self.retry)
        for button in (self.open_button, web, self.retry_button):
            row.addWidget(button)
        row.addStretch()
        card.body.addLayout(row)
        layout.addWidget(card)

        card = Card()
        card.body.addWidget(label("Storage", bold=True))
        self.bar = QProgressBar(textVisible=False, maximum=1000)
        self.bar.setFixedHeight(10)
        self.storage = label("Not available yet", dim=True)
        card.body.addWidget(self.bar)
        card.body.addWidget(self.storage)
        layout.addWidget(card)

        card = Card()
        card.body.addWidget(label("Transfers", bold=True))
        self.transfers = label("Nothing is being transferred", dim=True)
        card.body.addWidget(self.transfers)
        layout.addWidget(card)
        layout.addStretch()

    def set_status(self, state: str, message: str, mountpoint: str) -> None:
        color, title = {
            mount.MOUNTED: (GREEN, "Connected"),
            mount.STARTING: (BLUE, "Connecting…"),
            mount.STOPPING: (AMBER, "Disconnecting…"),
            mount.ERROR: (RED, "Not connected"),
            mount.STOPPED: (GREY, "Disconnected"),
        }[state]
        self.dot.set_color(color)
        self.title.setText(title)
        text = f"Your files are in {mountpoint}" if state == mount.MOUNTED else message
        if state == mount.ERROR:
            text += "\nTrying again automatically."
        self.detail.setText(text)
        self.open_button.setEnabled(state == mount.MOUNTED)
        self.retry_button.setVisible(state in (mount.ERROR, mount.STOPPED))

    def set_storage(self, info: dict) -> None:
        used, total = info.get("used"), info.get("total")
        if used is None:
            return
        self.bar.setVisible(bool(total))
        if total:
            self.bar.setValue(min(1000, int(used / total * 1000)))
            text = f"{human_size(used)} of {human_size(total)} used"
        else:
            text = f"{human_size(used)} used"
        if info.get("trashed"):
            text += f" · {human_size(info['trashed'])} in trash"
        self.storage.setText(text)

    def set_transfers(self, running: list, queue: list) -> None:
        lines = []
        for item in running[:5]:
            verb = "Uploading" if item.get("dstFs") else "Downloading"
            lines.append(f"{verb} {Path(item.get('name', '')).name} — {item.get('percentage', 0)}% "
                         f"at {human_size(item.get('speed') or 0)}/s")
        waiting = [q for q in queue if not q.get("uploading")]
        if waiting:
            failing = sum(1 for q in waiting if q.get("tries"))
            lines.append(f"{len(waiting)} waiting to upload" + (f" ({failing} being retried)" if failing else ""))
        self.transfers.setText("\n".join(lines) or "Nothing is being transferred")


class ActivityPage(QWidget):
    LIMIT = 300

    def __init__(self):
        super().__init__()
        layout = page_layout(self, "Activity")
        self.empty = label("Uploads, downloads and synced files show up here.", dim=True)
        layout.addWidget(self.empty)
        self.list = QListWidget(alternatingRowColors=True)
        self.list.setTextElideMode(Qt.TextElideMode.ElideMiddle)
        self.list.setHorizontalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAlwaysOff)
        layout.addWidget(self.list, 1)

    def add(self, items: list[dict]) -> None:
        self.empty.hide()
        for item in items:
            text = f"{time.strftime('%H:%M')}   {item['action']}   {item['name']}"
            if item["error"]:
                text += f"   failed: {item['error']}"
            elif item["size"] > 0:
                text += f"   ({human_size(item['size'])})"
            row = QListWidgetItem(text)
            row.setToolTip(text)
            self.list.insertItem(0, row)
        while self.list.count() > self.LIMIT:
            self.list.takeItem(self.list.count() - 1)


class SettingsPage(QScrollArea):
    remount_needed = pyqtSignal()
    limits_changed = pyqtSignal()
    interval_changed = pyqtSignal()
    autostart_toggled = pyqtSignal(bool)
    sign_in_again = pyqtSignal()
    sign_out = pyqtSignal()

    def __init__(self, settings, autostart_enabled: bool):
        super().__init__()
        self.settings = settings
        self.setWidgetResizable(True)
        self.setFrameShape(QScrollArea.Shape.NoFrame)
        content = QWidget()
        self.setWidget(content)
        layout = page_layout(content, "Settings")

        card = Card()
        card.body.addWidget(label("Account", bold=True))
        row = QHBoxLayout()
        self.account = label()
        self.again_button = QPushButton("Sign in again")
        self.again_button.clicked.connect(self.sign_in_again)
        self.out_button = QPushButton("Disconnect account…")
        self.out_button.clicked.connect(self.sign_out)
        row.addWidget(self.account, 1)
        row.addWidget(self.again_button)
        row.addWidget(self.out_button)
        card.body.addLayout(row)
        layout.addWidget(card)

        card = Card()
        card.body.addWidget(label("Drive folder", bold=True))
        form = QFormLayout()
        row = QHBoxLayout()
        self.mountpoint = QLineEdit(settings.mountpoint, readOnly=True)
        browse = QPushButton("Change…")
        browse.clicked.connect(self._browse)
        row.addWidget(self.mountpoint, 1)
        row.addWidget(browse)
        form.addRow("Location", row)
        self.cache = QSpinBox(minimum=1, maximum=2000, suffix=" GB", value=settings.cache_size_gb)
        form.addRow("Local cache limit", self.cache)
        card.body.addLayout(form)
        self.shared = QCheckBox("Show “Shared with me”", checked=settings.show_shared_with_me)
        self.drives = QCheckBox("Show shared drives", checked=settings.show_shared_drives)
        card.body.addWidget(self.shared)
        card.body.addWidget(self.drives)
        self.apply = QPushButton("Apply and reconnect", enabled=False)
        self.apply.clicked.connect(self._apply)
        card.body.addWidget(self.apply, alignment=Qt.AlignmentFlag.AlignLeft)
        for signal in (self.cache.valueChanged, self.shared.toggled, self.drives.toggled,
                       self.mountpoint.textChanged):
            signal.connect(lambda *_: self.apply.setEnabled(True))
        layout.addWidget(card)

        card = Card()
        card.body.addWidget(label("Transfers", bold=True))
        form = QFormLayout()

        def limit(value: float) -> QDoubleSpinBox:
            return QDoubleSpinBox(maximum=10000, decimals=1, singleStep=0.5, suffix=" MB/s",
                                  specialValueText="Unlimited", value=value)

        self.up, self.down = limit(settings.upload_limit_mb), limit(settings.download_limit_mb)
        self.interval = QSpinBox(minimum=1, maximum=1440, suffix=" min", value=settings.sync_interval_min)
        form.addRow("Upload limit", self.up)
        form.addRow("Download limit", self.down)
        form.addRow("Check synced folders every", self.interval)
        card.body.addLayout(form)
        for spin in (self.up, self.down):
            spin.setKeyboardTracking(False)
            spin.valueChanged.connect(self._limits)
        self.interval.setKeyboardTracking(False)
        self.interval.valueChanged.connect(self._interval)
        layout.addWidget(card)

        card = Card()
        card.body.addWidget(label("General", bold=True))
        autostart = QCheckBox("Start when I log in", checked=autostart_enabled)
        autostart.toggled.connect(self.autostart_toggled)
        notify = QCheckBox("Show notifications", checked=settings.notifications)
        notify.toggled.connect(self._notify)
        card.body.addWidget(autostart)
        card.body.addWidget(notify)
        layout.addWidget(card)
        layout.addStretch()

    def refresh(self) -> None:
        self.account.setText(self.settings.account or "Not signed in")

    def _browse(self) -> None:
        path = QFileDialog.getExistingDirectory(self, "Choose an empty folder", str(Path.home()))
        if path:
            self.mountpoint.setText(path)

    def _apply(self) -> None:
        s = self.settings
        s.mountpoint = self.mountpoint.text()
        s.cache_size_gb = self.cache.value()
        s.show_shared_with_me, s.show_shared_drives = self.shared.isChecked(), self.drives.isChecked()
        s.save()
        self.apply.setEnabled(False)
        self.remount_needed.emit()

    def _limits(self) -> None:
        self.settings.upload_limit_mb, self.settings.download_limit_mb = self.up.value(), self.down.value()
        self.settings.save()
        self.limits_changed.emit()

    def _interval(self) -> None:
        self.settings.sync_interval_min = self.interval.value()
        self.settings.save()
        self.interval_changed.emit()

    def _notify(self, on: bool) -> None:
        self.settings.notifications = on
        self.settings.save()
