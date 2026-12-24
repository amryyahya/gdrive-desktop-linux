"""Icons, formatting and small widgets shared by the pages."""

import re
import time
from pathlib import Path

from PyQt6.QtCore import QByteArray, QRectF, Qt
from PyQt6.QtGui import QColor, QIcon, QPainter, QPixmap
from PyQt6.QtSvg import QSvgRenderer
from PyQt6.QtWidgets import QFrame, QLabel, QSizePolicy, QVBoxLayout, QWidget

ICONS = Path(__file__).parent.parent / "icons"
GREEN, BLUE, AMBER, RED, GREY = "#2e9e5b", "#2f7de1", "#d98a00", "#d64545", "#8a8f98"

_BADGES = {
    "ok": (GREEN, "M41 47l4.500 4.500 8-9"),
    "busy": (BLUE, "M41 44a7 7 0 0 1 12-3m1 7a7 7 0 0 1-12 3M53.500 36v5.500H48M41 56v-5.500h5.500"),
    "paused": (GREY, "M44 41.500v11M51 41.500v11"),
    "error": (RED, "M47.500 40v8M47.500 53.200v.1"),
}


def _render(svg: str) -> QIcon:
    renderer, icon = QSvgRenderer(QByteArray(svg.encode())), QIcon()
    for size in (16, 22, 24, 32, 48, 64, 128):
        pixmap = QPixmap(size, size)
        pixmap.fill(Qt.GlobalColor.transparent)
        painter = QPainter(pixmap)
        renderer.render(painter, QRectF(0, 0, size, size))
        painter.end()
        icon.addPixmap(pixmap)
    return icon


def app_icon() -> QIcon:
    return _render((ICONS / "app.svg").read_text())


def status_icon(badge: str) -> QIcon:
    """Tray icon: the app icon, moved up and left a little to leave room for the badge."""
    color, path = _BADGES[badge]
    icon = (ICONS / "app.svg").read_text()
    view, shapes = re.search(r'viewBox="([^"]+)"[^>]*>(.*)</svg>', icon, re.S).groups()
    x, y, width, _ = map(float, view.split())
    return _render(
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64">'
        f'<g transform="translate(-1 -3) scale({62 / width}) translate({-x} {-y})">{shapes}</g>'
        f'<circle cx="47.500" cy="47" r="15" fill="{color}" stroke="#fff" stroke-width="2"/>'
        f'<path d="{path}" fill="none" stroke="#fff" stroke-width="4" stroke-linecap="round" '
        f'stroke-linejoin="round"/></svg>')


def human_size(n: float) -> str:
    if n < 0:
        return ""
    for unit in ("B", "KB", "MB", "GB"):
        if n < 1024:
            return f"{n:.0f} {unit}" if unit == "B" or n >= 100 else f"{n:.1f} {unit}"
        n /= 1024
    return f"{n:.1f} TB"


def ago(timestamp: float) -> str:
    if not timestamp:
        return "never"
    seconds = max(0, time.time() - timestamp)
    if seconds < 60:
        return "just now"
    for size, name in ((86400, "day"), (3600, "hour"), (60, "minute")):
        if seconds >= size:
            n = int(seconds // size)
            return f"{n} {name}{'s' if n > 1 else ''} ago"
    return "just now"


def label(text: str = "", *, size: float = 1.0, bold: bool = False, dim: bool = False) -> QLabel:
    # Plain text throughout: labels show file names and server messages.
    widget = QLabel(text)
    widget.setTextFormat(Qt.TextFormat.PlainText)
    widget.setWordWrap(True)
    font = widget.font()
    font.setPointSizeF(font.pointSizeF() * size)
    font.setBold(bold)
    widget.setFont(font)
    if dim:
        color = widget.palette().color(widget.foregroundRole())
        color.setAlphaF(0.68)
        palette = widget.palette()
        palette.setColor(widget.foregroundRole(), color)
        widget.setPalette(palette)
    widget.setSizePolicy(QSizePolicy.Policy.Preferred, QSizePolicy.Policy.Minimum)
    return widget


class Dot(QWidget):
    """Coloured status dot."""

    def __init__(self, size: int = 12):
        super().__init__()
        self.setFixedSize(size, size)
        self._color = QColor(GREY)

    def set_color(self, color: str) -> None:
        self._color = QColor(color)
        self.update()

    def paintEvent(self, _event) -> None:
        painter = QPainter(self)
        painter.setRenderHint(QPainter.RenderHint.Antialiasing)
        painter.setPen(Qt.PenStyle.NoPen)
        painter.setBrush(self._color)
        painter.drawEllipse(self.rect())


class Card(QFrame):
    def __init__(self):
        super().__init__()
        self.setObjectName("card")
        self.setStyleSheet(
            "#card { background: palette(base); border: 1px solid rgba(128,128,128,0.28); border-radius: 10px; }")
        self.body = QVBoxLayout(self)
        self.body.setContentsMargins(18, 16, 18, 16)
        self.body.setSpacing(10)


def page_layout(widget: QWidget, title: str) -> QVBoxLayout:
    layout = QVBoxLayout(widget)
    layout.setContentsMargins(28, 24, 28, 24)
    layout.setSpacing(14)
    layout.addWidget(label(title, size=1.6, bold=True))
    return layout
