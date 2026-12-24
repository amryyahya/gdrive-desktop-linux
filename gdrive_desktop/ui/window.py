"""Main window: sidebar plus pages, or onboarding when no account is set."""

from PyQt6.QtCore import pyqtSignal
from PyQt6.QtWidgets import QHBoxLayout, QListWidget, QMainWindow, QStackedWidget, QWidget

from .. import APP_NAME
from .common import app_icon


class MainWindow(QMainWindow):
    hidden = pyqtSignal()

    def __init__(self, onboarding: QWidget, pages: list[tuple[str, QWidget]]):
        super().__init__()
        self.setWindowTitle(APP_NAME)
        self.setWindowIcon(app_icon())
        self.resize(860, 640)
        self.root = QStackedWidget()
        self.setCentralWidget(self.root)
        self.root.addWidget(onboarding)
        main = QWidget()
        row = QHBoxLayout(main)
        row.setContentsMargins(0, 0, 0, 0)
        row.setSpacing(0)
        self.nav = QListWidget()
        self.nav.setFixedWidth(180)
        self.nav.setStyleSheet(
            "QListWidget { border: none; background: palette(window); padding: 14px 8px; outline: none; }"
            "QListWidget::item { padding: 9px 12px; border-radius: 7px; margin: 1px 0; }"
            "QListWidget::item:selected { background: palette(highlight); color: palette(highlighted-text); }")
        self.stack = QStackedWidget()
        for title, page in pages:
            self.nav.addItem(title)
            self.stack.addWidget(page)
        self.nav.currentRowChanged.connect(self.stack.setCurrentIndex)
        self.nav.setCurrentRow(0)
        row.addWidget(self.nav)
        row.addWidget(self.stack, 1)
        self.root.addWidget(main)

    def show_onboarding(self, on: bool) -> None:
        self.root.setCurrentIndex(0 if on else 1)

    def present(self) -> None:
        self.showNormal()
        self.raise_()
        self.activateWindow()

    def closeEvent(self, event) -> None:
        event.ignore()  # keeps running in the tray; Quit is in the tray menu
        self.hide()
        self.hidden.emit()
