"""Thin layer over the rclone binary: one-shot commands, the RC API, command lines."""

import http.client
import json
import os
import re
import shutil
import socket
import subprocess
from dataclasses import dataclass
from pathlib import Path

from . import APP_ID, paths
from .settings import Settings, SyncPair

MIN_VERSION = (1, 66)  # first release with the bisync flags we rely on
MY_DRIVE = "My Drive"
SHARED_WITH_ME = "Shared with me"
# Google Docs/Sheets/Slides have no file content; expose them as links to the web editor.
DOC_FORMAT = "link.html"


class RcloneError(RuntimeError):
    pass


def binary() -> str | None:
    return shutil.which("rclone")


def clean_error(text: str) -> str:
    """Reduce rclone's stderr to its last meaningful line."""
    lines = []
    for line in text.splitlines():
        line = line.strip()
        if line.startswith("{"):
            try:
                line = json.loads(line).get("msg", line).strip()
            except ValueError:
                pass
        line = re.sub(r"^\d{4}/\d\d/\d\d \d\d:\d\d:\d\d ", "", line)
        line = re.sub(r"^(CRITICAL|ERROR|NOTICE|Fatal error|Error)\s*:\s*", "", line)
        if line and not line.startswith("Usage:"):
            lines.append(line)
    return lines[-1] if lines else "rclone failed without an error message"


def friendly_error(text: str) -> str:
    low = text.lower()
    if any(s in low for s in ("invalid_grant", "token expired", "empty token", "unauthorized_client",
                              "invalid_client", "deleted_client")):
        return "Google rejected the saved sign-in. Sign in again from Settings."
    if any(s in low for s in ("no such host", "network is unreachable", "connection refused",
                              "i/o timeout", "temporary failure in name resolution")):
        return "Can't reach Google Drive. Check your internet connection."
    return text


def run(args: list[str], timeout: float = 60) -> str:
    exe = binary()
    if not exe:
        raise RcloneError("rclone is not installed")
    try:
        proc = subprocess.run(
            [exe, *args, "--ask-password=false"],
            stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        raise RcloneError("Timed out waiting for Google Drive") from None
    if proc.returncode:
        raise RcloneError(friendly_error(clean_error(proc.stderr)))
    return proc.stdout


def version() -> tuple[int, int]:
    match = re.search(r"v(\d+)\.(\d+)", run(["version"], 10))
    return (int(match[1]), int(match[2])) if match else (0, 0)


# --- accounts -------------------------------------------------------------

@dataclass
class Account:
    name: str
    has_client_id: bool


def _config() -> dict:
    return json.loads(run(["config", "dump"], 15) or "{}")


def accounts() -> list[Account]:
    """Google Drive remotes in the user's rclone config that have been signed in."""
    return [
        Account(name, bool(cfg.get("client_id")))
        for name, cfg in sorted(_config().items())
        if cfg.get("type") == "drive"
        and (cfg.get("token") or cfg.get("service_account_file") or cfg.get("service_account_credentials"))
    ]


def remote_names() -> set[str]:
    return set(_config())


def delete_remote(name: str) -> None:
    run(["config", "delete", name], 15)


def about(account: str) -> dict:
    return json.loads(run(["about", f"{account}:", "--json"], 45))


def shared_drives(account: str) -> list[tuple[str, str]]:
    return [(d["id"], d["name"]) for d in json.loads(run(["backend", "drives", f"{account}:"], 60) or "[]")]


def list_dirs(account: str, path: str) -> list[str]:
    out = run(["lsjson", "--dirs-only", "--no-modtime", "--no-mimetype", f"{account}:{path}"], 60)
    return sorted((item["Name"] for item in json.loads(out)), key=str.casefold)


def web_url(target: str) -> str:
    """Address of a file or folder on drive.google.com. Does not change its sharing."""
    # `lsjson --stat` knows no ID for folders, so look the item up in its parent.
    base, _, path = target.partition(":")
    parent, _, name = path.rstrip("/").rpartition("/")
    item = json.loads(run(["rc", "--loopback", "operations/stat", f"fs={base}:{parent}", f"remote={name}"], 60))["item"] or {}
    file_id = (item.get("ID") or "").split("\t")[0]  # shortcuts report "target\tshortcut"
    if not file_id:
        raise RcloneError("Google Drive did not return an ID for this item")
    if item.get("IsDir"):
        return f"https://drive.google.com/drive/folders/{file_id}"
    return f"https://drive.google.com/open?id={file_id}"


# --- mount ----------------------------------------------------------------

def mount_remote(account: str) -> str:
    """Name of the helper remote. It must stay stable: rclone files not-yet-uploaded
    data in its cache under this name."""
    return f"{APP_ID}-{account}"


def _label(name: str, used: set[str]) -> str:
    # '=' and '/' have a meaning in combine upstreams, '"' in its list syntax.
    base = re.sub(r'[=/"\x00-\x1f]', "-", name).strip() or "Shared drive"
    label, n = base, 2
    while label in used or label in (".", ".."):
        label, n = f"{base} ({n})", n + 1
    return label


def build_upstreams(account: str, shared_with_me: bool, drives: list[tuple[str, str]]) -> dict[str, str]:
    fmt = f"export_formats={DOC_FORMAT}"
    result = {MY_DRIVE: f"{account},{fmt}:"}
    if shared_with_me:
        result[SHARED_WITH_ME] = f"{account},shared_with_me=true,{fmt}:"
    for drive_id, name in drives:
        # Reserve the label even when the section is hidden, so it never changes meaning.
        label = _label(name, set(result) | {SHARED_WITH_ME})
        result[label] = f"{account},team_drive={drive_id},{fmt}:"
    return result


def save_mount_remote(account: str, upstreams: dict[str, str]) -> None:
    value = " ".join(f'"{label}={remote}"' for label, remote in upstreams.items())
    run(["config", "create", mount_remote(account), "combine", f"upstreams={value}", "--non-interactive"], 15)


def mount_socket() -> Path:
    return paths.runtime_dir() / "mount.sock"


def mount_args(settings: Settings) -> list[str]:
    return [
        "mount", f"{mount_remote(settings.account)}:", settings.mountpoint,
        "--vfs-cache-mode", "full",
        "--vfs-cache-max-size", f"{settings.cache_size_gb}Gi",
        "--vfs-cache-max-age", "720h",
        "--vfs-cache-min-free-space", "1Gi",
        "--vfs-write-back", "5s",
        "--vfs-fast-fingerprint",
        "--cache-dir", str(paths.cache_dir()),
        "--dir-cache-time", "10m",
        "--poll-interval", "15s",
        "--umask", "077",
        "--bwlimit", settings.bwlimit(),
        "--rc", "--rc-addr", f"unix://{mount_socket()}", "--rc-no-auth",
        "--use-json-log", "--log-level", "NOTICE",
        "--ask-password=false",
    ]


# --- two-way sync ---------------------------------------------------------

SYNC_EXCLUDES = ["*.partial", ".~lock.*#", "~$*", ".Trash-*/**", ".directory"]


def mkdir_args(pair: SyncPair) -> list[str]:
    return ["mkdir", pair.target(), "--use-json-log", "--ask-password=false"]


def bisync_args(pair: SyncPair, settings: Settings, backup_dir: Path, *,
                resync: bool = False, force: bool = False) -> list[str]:
    args = [
        "bisync", pair.local, pair.target(),
        "--workdir", str(paths.state_dir() / "sync" / pair.id),
        # Survive interruptions, but never guess when a listing looks wrong.
        "--resilient", "--recover", "--max-lock", "2m",
        "--conflict-resolve", "newer", "--conflict-loser", "num",
        "--create-empty-src-dirs",
        "--backup-dir1", str(backup_dir),
        "--drive-skip-gdocs", "--drive-skip-dangling-shortcuts",
        "--bwlimit", settings.bwlimit(),
        "--use-json-log", "-v", "--stats", "0", "--ask-password=false",
    ]
    for pattern in SYNC_EXCLUDES:
        args += ["--exclude", pattern]
    if resync:
        args += ["--resync", "--resync-mode", "newer"]
    if force:
        args.append("--force")
    return args


# --- remote control -------------------------------------------------------

class _UnixConnection(http.client.HTTPConnection):
    def __init__(self, path: str, timeout: float | None):
        super().__init__("localhost", timeout=timeout)
        self._path = path

    def connect(self) -> None:
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect(self._path)


def rc(sock: Path | str, command: str, params: dict | None = None, timeout: float | None = 5) -> dict:
    conn = _UnixConnection(os.fspath(sock), timeout)
    try:
        conn.request("POST", "/" + command, json.dumps(params or {}), {"Content-Type": "application/json"})
        response = conn.getresponse()
        body = json.loads(response.read() or b"{}")
    except (OSError, ValueError, http.client.HTTPException) as exc:
        raise RcloneError(f"rclone is not responding ({exc})") from exc
    finally:
        conn.close()
    if response.status != 200:
        raise RcloneError(friendly_error(body.get("error", "unknown rclone error")))
    return body
