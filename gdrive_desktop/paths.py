"""XDG locations. Read lazily from the environment so tests can redirect them."""

import os
import tempfile
from pathlib import Path

from . import APP_ID


def _xdg(var: str, default: str) -> Path:
    value = os.environ.get(var, "")
    return Path(value) if os.path.isabs(value) else Path.home() / default


def config_dir() -> Path:
    return _xdg("XDG_CONFIG_HOME", ".config") / APP_ID


def cache_dir() -> Path:
    return _xdg("XDG_CACHE_HOME", ".cache") / APP_ID


def state_dir() -> Path:
    return _xdg("XDG_STATE_HOME", ".local/state") / APP_ID


def data_dir() -> Path:
    return _xdg("XDG_DATA_HOME", ".local/share") / APP_ID


def autostart_file() -> Path:
    return _xdg("XDG_CONFIG_HOME", ".config") / "autostart" / f"{APP_ID}.desktop"


def runtime_dir() -> Path:
    """Private (0700) directory for sockets; they give full control over the mount."""
    base = os.environ.get("XDG_RUNTIME_DIR")
    path = Path(base) / APP_ID if base else Path(tempfile.gettempdir()) / f"{APP_ID}-{os.getuid()}"
    path.mkdir(mode=0o700, parents=True, exist_ok=True)
    info = path.lstat()
    if path.is_symlink() or info.st_uid != os.getuid():
        raise RuntimeError(f"{path} is not owned by the current user")
    path.chmod(0o700)
    return path
