"""Synced folders page and the dialog to add one."""

from pathlib import Path

from PyQt6.QtCore import Qt, pyqtSignal
from PyQt6.QtWidgets import (QDialog, QDialogButtonBox, QFileDialog, QHBoxLayout, QLineEdit,
                             QMessageBox, QPushButton, QScrollArea, QTreeWidget, QTreeWidgetItem,
                             QVBoxLayout, QWidget)

from .. import rclone, sync
from ..settings import SyncPair
from ..tasks import run_async
from .common import AMBER, BLUE, GREEN, GREY, RED, Card, Dot, ago, label, page_layout

PATH_ROLE = Qt.ItemDataRole.UserRole


class AddFolderDialog(QDialog):
    def __init__(self, settings, parent: QWidget | None = None):
        super().__init__(parent)
        self.settings = settings
        self.pair: SyncPair | None = None
        self.setWindowTitle("Add synced folder")
        self.resize(520, 520)
        layout = QVBoxLayout(self)
        layout.addWidget(label("Folder on this computer", bold=True))
        row = QHBoxLayout()
        self.local = QLineEdit(readOnly=True, placeholderText="Choose a folder")
        browse = QPushButton("Browse…")
        browse.clicked.connect(self._browse)
        row.addWidget(self.local, 1)
        row.addWidget(browse)
        layout.addLayout(row)
        layout.addWidget(label("Folder in My Drive", bold=True))
        self.tree = QTreeWidget(headerHidden=True)
        self.tree.itemExpanded.connect(self._load)
        self.tree.currentItemChanged.connect(self._validate)
        layout.addWidget(self.tree, 1)
        self.new_name = QLineEdit(placeholderText="Optional: create this new folder inside the selected one")
        self.new_name.textChanged.connect(self._validate)
        layout.addWidget(self.new_name)
        layout.addWidget(label(
            "The first sync merges both folders and deletes nothing. After that, changes and deletions "
            "are carried over in both directions. Google Docs, Sheets and Slides are skipped.", dim=True))
        self.problem = label()
        layout.addWidget(self.problem)
        self.buttons = QDialogButtonBox(
            QDialogButtonBox.StandardButton.Ok | QDialogButtonBox.StandardButton.Cancel)
        self.buttons.button(QDialogButtonBox.StandardButton.Ok).setText("Start syncing")
        self.buttons.accepted.connect(self.accept)
        self.buttons.rejected.connect(self.reject)
        layout.addWidget(self.buttons)
        root = self._item("My Drive", "")
        self.tree.addTopLevelItem(root)
        root.setExpanded(True)
        self.tree.setCurrentItem(root)
        self._validate()

    def _item(self, name: str, path: str) -> QTreeWidgetItem:
        item = QTreeWidgetItem([name])
        item.setData(0, PATH_ROLE, path)
        item.addChild(QTreeWidgetItem(["Loading…"]))  # replaced on first expand
        return item

    def _load(self, item: QTreeWidgetItem) -> None:
        if item.childCount() != 1 or item.child(0).data(0, PATH_ROLE) is not None:
            return
        path, account = item.data(0, PATH_ROLE), self.settings.account

        def show(names: list[str]) -> None:
            if not self.isVisible():
                return
            item.takeChildren()
            item.addChildren([self._item(n, f"{path}/{n}" if path else n) for n in names])

        def fail(exc: Exception) -> None:
            if self.isVisible():
                item.setExpanded(False)
                self.problem.setText(str(exc))

        run_async(lambda: rclone.list_dirs(account, path), show, fail)

    def _browse(self) -> None:
        path = QFileDialog.getExistingDirectory(self, "Folder to sync", str(Path.home()))
        if path:
            self.local.setText(path)
            self._validate()

    def _remote_path(self) -> str | None:
        item = self.tree.currentItem()
        base = item.data(0, PATH_ROLE) if item else None
        if base is None:
            return None
        return "/".join(p for p in (base, self.new_name.text().strip()) if p)

    def _validate(self, *_args) -> None:
        remote, local, problem = self._remote_path(), self.local.text(), None
        name = self.new_name.text().strip()
        if "/" in name or name in (".", ".."):
            problem = "Folder names can't contain “/”."
        elif local:
            problem = sync.check_local_folder(local, self.settings)
        if not problem and remote is not None:
            problem = sync.check_remote_folder(self.settings.account, remote, self.settings)
        self.problem.setText(problem or "")
        self.buttons.button(QDialogButtonBox.StandardButton.Ok).setEnabled(
            bool(local) and remote is not None and not problem)

    def accept(self) -> None:
        self.pair = SyncPair(self.local.text(), self.settings.account, self._remote_path() or "")
        super().accept()


class SyncPage(QWidget):
    folder_added = pyqtSignal(object)

    def __init__(self, manager: sync.SyncManager, settings):
        super().__init__()
        self.manager, self.settings = manager, settings
        layout = page_layout(self, "Synced folders")
        layout.addWidget(label(
            "Folders kept on this computer and in Drive at the same time, so they also work offline.", dim=True))
        row = QHBoxLayout()
        add = QPushButton("Add folder…")
        add.clicked.connect(self._add)
        self.now = QPushButton("Sync now")
        self.now.clicked.connect(lambda: manager.sync_all(manual=True))
        self.pause = QPushButton()
        self.pause.clicked.connect(lambda: manager.set_paused(not settings.sync_paused))
        for button in (add, self.now, self.pause):
            row.addWidget(button)
        row.addStretch()
        layout.addLayout(row)
        scroll = QScrollArea(widgetResizable=True)
        scroll.setFrameShape(QScrollArea.Shape.NoFrame)
        content = QWidget()
        scroll.setWidget(content)
        scroll.viewport().setAutoFillBackground(False)
        content.setAutoFillBackground(False)
        self.rows = QVBoxLayout(content)
        self.rows.setContentsMargins(0, 0, 0, 0)
        self.rows.addStretch()
        layout.addWidget(scroll, 1)
        manager.changed.connect(self.refresh)
        self.refresh()

    def refresh(self) -> None:
        self.pause.setText("Resume" if self.settings.sync_paused else "Pause")
        self.now.setEnabled(bool(self.manager.folders))
        while self.rows.count() > 1:
            old = self.rows.takeAt(0).widget()
            old.hide()  # deletion is deferred; don't let it paint until then
            old.deleteLater()
        for index, folder in enumerate(self.manager.folders):
            self.rows.insertWidget(index, self._card(folder))

    def _card(self, folder: sync.FolderSync) -> Card:
        pair, card = folder.pair, Card()
        if folder.state in sync.ATTENTION:
            color = AMBER
        elif self.settings.sync_paused and folder.state == sync.IDLE:
            color = GREY
        else:
            color = {sync.ERROR: RED, sync.IDLE: GREEN if pair.last_success else GREY}.get(folder.state, BLUE)
        dot = Dot()
        dot.set_color(color)
        row = QHBoxLayout()
        row.addWidget(dot)
        row.addWidget(label(f"{pair.local}  ⇄  {pair.remote_label}", bold=True), 1)
        remove = QPushButton("Remove…")
        remove.clicked.connect(lambda: self._remove(folder))
        row.addWidget(remove)
        card.body.addLayout(row)
        paused = " · paused" if self.settings.sync_paused else ""
        card.body.addWidget(label(folder.message or f"Last synced {ago(pair.last_success)}{paused}", dim=True))
        actions = QHBoxLayout()
        if folder.state == sync.MASS_DELETE:
            self._action(actions, "Restore the files", lambda: self.manager.request(folder, resync=True))
            self._action(actions, "Delete on both sides…", lambda: self._force(folder))
        elif folder.state == sync.EMPTY_SIDE:
            self._action(actions, "Copy the files back", lambda: self.manager.request(folder, resync=True))
        elif folder.state == sync.NEEDS_MERGE:
            self._action(actions, "Merge both sides", lambda: self.manager.request(folder, resync=True))
        if actions.count():
            actions.addStretch()
            card.body.addLayout(actions)
        return card

    @staticmethod
    def _action(row: QHBoxLayout, text: str, callback) -> None:
        button = QPushButton(text)
        button.clicked.connect(lambda: callback())
        row.addWidget(button)

    def _confirm(self, title: str, text: str, yes: str) -> bool:
        box = QMessageBox(QMessageBox.Icon.Question, title, text, parent=self)
        box.setTextFormat(Qt.TextFormat.PlainText)
        confirm = box.addButton(yes, QMessageBox.ButtonRole.AcceptRole)
        box.setDefaultButton(box.addButton(QMessageBox.StandardButton.Cancel))
        box.exec()
        return box.clickedButton() is confirm

    def _force(self, folder: sync.FolderSync) -> None:
        if self._confirm("Delete on both sides?",
                         "The deletions will be carried over to the other side. Files removed from Drive go to "
                         f"Drive's trash; files removed here are kept for {sync.BACKUP_DAYS} days in\n"
                         f"{sync.backup_root(folder.pair.id)}", "Delete on both sides"):
            self.manager.request(folder, force=True)

    def _remove(self, folder: sync.FolderSync) -> None:
        if self._confirm("Stop syncing?",
                         f"{folder.pair.local} will no longer be synced. No files are deleted on either side.",
                         "Stop syncing"):
            self.manager.remove(folder)

    def _add(self) -> None:
        dialog = AddFolderDialog(self.settings, self)
        dialog.open()
        dialog.accepted.connect(lambda: self.folder_added.emit(dialog.pair))
        dialog.finished.connect(dialog.deleteLater)
