"""User settings, stored as JSON. No credentials are kept here: rclone owns those."""

import json
import os
import uuid
from dataclasses import asdict, dataclass, field, fields
from pathlib import Path

from . import paths


@dataclass
class SyncPair:
    """A local folder kept in two-way sync with a folder in My Drive."""

    local: str
    remote: str  # rclone remote (account) name
    remote_path: str  # path inside My Drive, "" for the root
    id: str = field(default_factory=lambda: uuid.uuid4().hex[:12])
    # False until a first sync with content succeeded. Until then every run is a
    # "resync" (a merge which never deletes anything).
    initialized: bool = False
    last_success: float = 0.0
    # Folder ID and name if the folder is in a computer (added in the Rust version), not My Drive
    computer_id: str = ""
    computer_name: str = ""

    def target(self, *inside: str) -> str:
        """rclone target of the synced Drive folder, or of something inside it"""
        root = f"{self.remote},root_folder_id={self.computer_id}" if self.computer_id else self.remote
        return f"{root}:" + "/".join(p for p in (self.remote_path, *inside) if p)

    @property
    def remote_label(self) -> str:
        return f"{self.computer_name if self.computer_id else 'My Drive'}/{self.remote_path}"


@dataclass
class Settings:
    account: str = ""  # rclone remote name
    account_created_by_app: bool = False
    mountpoint: str = field(default_factory=lambda: str(Path.home() / "GoogleDrive"))
    show_shared_with_me: bool = True
    show_shared_drives: bool = True
    cache_size_gb: int = 10
    upload_limit_mb: float = 0.0  # MiB/s, 0 = unlimited
    download_limit_mb: float = 0.0
    sync_interval_min: int = 5
    sync_paused: bool = False
    notifications: bool = True
    # Label shown in the mount -> rclone remote string, as last mounted.
    upstreams: dict[str, str] = field(default_factory=dict)
    pairs: list[SyncPair] = field(default_factory=list)
    # Used by the Rust version only; kept here so that saving doesn't drop them.
    thumbnails: bool = True
    computers: list[dict] = field(default_factory=list)

    @staticmethod
    def file() -> Path:
        return paths.config_dir() / "settings.json"

    @classmethod
    def load(cls) -> "Settings":
        try:
            raw = json.loads(cls.file().read_text())
        except FileNotFoundError:
            return cls()
        except (OSError, ValueError):
            # Keep the unreadable file for inspection rather than overwriting it.
            try:
                cls.file().replace(cls.file().with_suffix(".json.broken"))
            except OSError:
                pass
            return cls()
        known = {f.name for f in fields(cls)}
        pair_keys = {f.name for f in fields(SyncPair)}
        data = {k: v for k, v in raw.items() if k in known}
        data["pairs"] = [
            SyncPair(**{k: v for k, v in p.items() if k in pair_keys}) for p in raw.get("pairs", [])
        ]
        return cls(**data)

    def save(self) -> None:
        target = self.file()
        target.parent.mkdir(parents=True, exist_ok=True)
        tmp = target.with_suffix(".tmp")
        with open(tmp, "w") as fh:
            json.dump(asdict(self), fh, indent=2)
            fh.flush()
            os.fsync(fh.fileno())
        tmp.replace(target)

    def bwlimit(self) -> str:
        def one(v: float) -> str:
            return f"{int(v * 1024)}Ki" if v > 0 else "off"

        up, down = one(self.upload_limit_mb), one(self.download_limit_mb)
        return "off" if up == down == "off" else f"{up}:{down}"
