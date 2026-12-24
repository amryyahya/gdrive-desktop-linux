"""First-run page: use an existing rclone account or sign in with Google."""

from PyQt6.QtCore import Qt, QUrl, pyqtSignal
from PyQt6.QtGui import QDesktopServices
from PyQt6.QtWidgets import (QComboBox, QFormLayout, QHBoxLayout, QLineEdit, QPushButton,
                             QScrollArea, QVBoxLayout, QWidget)

from .. import APP_NAME, rclone
from ..signin import NAME_RE, SignIn
from ..tasks import run_async
from .common import Card, app_icon, label

HELP_URL = "https://rclone.org/drive/#making-your-own-client-id"


class OnboardingPage(QScrollArea):
    account_ready = pyqtSignal(str, bool)  # remote name, created by this app

    def __init__(self, signin: SignIn):
        super().__init__()
        self.signin = signin
        self._active = False
        self._link = ""
        self.setWidgetResizable(True)
        self.setFrameShape(QScrollArea.Shape.NoFrame)
        content = QWidget()
        self.setWidget(content)
        outer = QHBoxLayout(content)
        column = QWidget()
        column.setMaximumWidth(560)
        outer.addWidget(column)
        layout = QVBoxLayout(column)
        layout.setContentsMargins(24, 28, 24, 28)
        layout.setSpacing(14)

        icon = label()
        icon.setPixmap(app_icon().pixmap(64, 64))
        icon.setAlignment(Qt.AlignmentFlag.AlignCenter)
        title = label(f"Welcome to {APP_NAME}", size=1.7, bold=True)
        title.setAlignment(Qt.AlignmentFlag.AlignCenter)
        subtitle = label("Your Google Drive as a folder on this computer. Unofficial; not made by Google.", dim=True)
        subtitle.setAlignment(Qt.AlignmentFlag.AlignCenter)
        for w in (icon, title, subtitle):
            layout.addWidget(w)

        self.existing = Card()
        self.existing.body.addWidget(label("Use an account already set up in rclone", bold=True))
        row = QHBoxLayout()
        self.accounts = QComboBox()
        self.use_button = QPushButton("Use this account")
        self.use_button.clicked.connect(
            lambda: self.account_ready.emit(self.accounts.currentData(), False))
        row.addWidget(self.accounts, 1)
        row.addWidget(self.use_button)
        self.existing.body.addLayout(row)
        self.existing_note = label(dim=True)
        self.existing.body.addWidget(self.existing_note)
        self.accounts.currentIndexChanged.connect(self._note)
        self.existing.hide()
        layout.addWidget(self.existing)

        card = Card()
        card.body.addWidget(label("Sign in with Google", bold=True))
        card.body.addWidget(label(
            "Use your own free Google OAuth client. rclone's shared one is being retired by its "
            "maintainers during 2026, so leaving these fields empty may not work.", dim=True))
        form = QFormLayout()
        self.name = QLineEdit("google-drive")
        self.client_id = QLineEdit(placeholderText="….apps.googleusercontent.com")
        self.client_secret = QLineEdit(echoMode=QLineEdit.EchoMode.Password)
        form.addRow("Account name", self.name)
        form.addRow("Client ID", self.client_id)
        form.addRow("Client secret", self.client_secret)
        card.body.addLayout(form)
        row = QHBoxLayout()
        help_button = QPushButton("How to get a client ID")
        help_button.clicked.connect(lambda: QDesktopServices.openUrl(QUrl(HELP_URL)))
        self.cancel_button = QPushButton("Cancel")
        self.cancel_button.clicked.connect(self._cancel)
        self.sign_button = QPushButton("Sign in")
        self.sign_button.setDefault(True)
        self.sign_button.clicked.connect(self._sign_in)
        row.addWidget(help_button)
        row.addStretch()
        row.addWidget(self.cancel_button)
        row.addWidget(self.sign_button)
        card.body.addLayout(row)
        self.status = label()
        card.body.addWidget(self.status)
        self.link_button = QPushButton("Browser didn't open? Open the sign-in page")
        self.link_button.clicked.connect(lambda: QDesktopServices.openUrl(QUrl(self._link)))
        card.body.addWidget(self.link_button)
        layout.addWidget(card)
        layout.addStretch()

        signin.succeeded.connect(self._succeeded)
        signin.failed.connect(self._failed)
        signin.link.connect(self._got_link)
        self._busy(False)

    def refresh(self) -> None:
        run_async(rclone.accounts, self._show_accounts, lambda e: self.status.setText(str(e)))

    def _show_accounts(self, accounts: list) -> None:
        self._has_client = {a.name: a.has_client_id for a in accounts}
        self.accounts.clear()
        for account in accounts:
            self.accounts.addItem(account.name, account.name)
        self.existing.setVisible(bool(accounts))

    def _note(self) -> None:
        name = self.accounts.currentData()
        ok = name is None or self._has_client.get(name, True)
        self.existing_note.setText("" if ok else
                                   "This account uses rclone's shared Google client, which is being retired "
                                   "during 2026. If it stops connecting, sign in below with your own client ID.")
        self.existing_note.setVisible(not ok)

    def _busy(self, busy: bool) -> None:
        self._active = busy
        for w in (self.name, self.client_id, self.client_secret, self.sign_button, self.use_button):
            w.setEnabled(not busy)
        self.cancel_button.setVisible(busy)
        self.link_button.hide()

    def _sign_in(self) -> None:
        name, cid, secret = (w.text().strip() for w in (self.name, self.client_id, self.client_secret))
        if not NAME_RE.match(name):
            self.status.setText("Account names can use letters, digits, “-” and “_”.")
        elif bool(cid) != bool(secret):
            self.status.setText("Enter both the client ID and the client secret, or neither.")
        else:
            self._busy(True)
            self.status.setText("Continue in your browser…")
            self.signin.start(name, cid, secret)

    def _got_link(self, link: str) -> None:
        if self._active:
            self._link = link
            self.link_button.show()

    def _cancel(self) -> None:
        self.signin.cancel()
        self._busy(False)
        self.status.setText("Sign-in cancelled.")

    def _succeeded(self, name: str) -> None:
        if self._active:
            self._busy(False)
            self.status.setText("")
            self.client_secret.clear()
            self.account_ready.emit(name, True)

    def _failed(self, message: str) -> None:
        if self._active:
            self._busy(False)
            self.status.setText(message)
