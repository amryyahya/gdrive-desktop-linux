"""Run blocking functions off the UI thread and deliver results back on it."""

import logging
from collections.abc import Callable

from PyQt6.QtCore import QObject, QRunnable, QThreadPool, pyqtSignal, pyqtSlot

log = logging.getLogger(__name__)


class _Dispatcher(QObject):
    done = pyqtSignal(object, object)

    def __init__(self) -> None:
        super().__init__()
        self.done.connect(self._deliver)

    @pyqtSlot(object, object)
    def _deliver(self, callback: Callable, value: object) -> None:
        callback(value)


class _Job(QRunnable):
    def __init__(self, dispatcher, fn, on_ok, on_error):
        super().__init__()
        self._args = dispatcher, fn, on_ok, on_error

    def run(self) -> None:
        dispatcher, fn, on_ok, on_error = self._args
        try:
            callback, value = on_ok, fn()
        except Exception as exc:  # reported to the caller, whatever it is
            log.info("background task failed: %s", exc)
            callback, value = on_error, exc
        if callback:
            try:
                dispatcher.done.emit(callback, value)
            except RuntimeError:
                pass  # application is shutting down


_dispatcher: _Dispatcher | None = None


def run_async(fn: Callable[[], object], on_ok: Callable | None = None,
              on_error: Callable[[Exception], None] | None = None) -> None:
    """Must first be called from the UI thread."""
    global _dispatcher
    if _dispatcher is None:
        _dispatcher = _Dispatcher()
    QThreadPool.globalInstance().start(_Job(_dispatcher, fn, on_ok, on_error))
