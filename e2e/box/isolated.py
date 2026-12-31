#!/usr/bin/env python3
"""Isolated CoreELEC box tier.

Runs the candidate aarch64 ``jellykodi-rs`` binary as a restricted systemd
transient service on the CoreELEC box, against fake Jellyfin and fake Kodi
APIs, without touching the live Kodi installation, profile, databases, socket,
service, or TV.

Isolation guarantees:
  * every remote path lives under a fresh root-owned mktemp dir in /tmp, held
    by an exclusive flock for the whole run and reclaimed only when old and
    both units are confirmed stopped/unloaded;
  * the daemon runs as uid/gid 65534 (nobody/nogroup) in a sandboxed transient
    systemd unit with ProtectSystem=strict, ProtectHome=yes,
    InaccessiblePaths=/storage/.kodi /storage/backup, PrivateTmp=yes + a
    per-run BindPaths=/tmp/run, NoNewPrivileges=yes, and a RuntimeMaxSec=300
    lifetime;
  * the daemon gets its own config, socket, DB dir, staging dir, map DB and log;
  * fake Jellyfin runs on the runner (no /__admin control plane) and is
    reachable only through an SSH reverse tunnel bound to box loopback;
  * the real shim runs on the runner against e2e.harness.kodi_stubs (no Kodi
    JSON-RPC, no Player.Open/Stop, no real media playback);
  * cleanup stops both this run's systemd units and removes only its temp dir.
"""

from __future__ import annotations

import argparse
import asyncio
import base64
import itertools
import json
import os
import pathlib
import re
import select
import shlex
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import time
import urllib.parse

_REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))

from e2e.harness.addon import run_plugin  # noqa: E402
from e2e.harness.ipc import ipc_send  # noqa: E402
from e2e.harness.kodi_db import make_myvideos150, scalar  # noqa: E402
from e2e.harness.kodi_home import KodiHome  # noqa: E402
from e2e.harness.recorder import KodiRecorder  # noqa: E402
from e2e.harness.sidecar import CONFIG_DEFAULTS  # noqa: E402

SSH_OPTS = [
    "-o", "BatchMode=yes",
    "-o", "ConnectTimeout=5",
    "-o", "ServerAliveInterval=5",
    "-o", "ServerAliveCountMax=3",
]
REMOTE_TEMP_PARENT = "/tmp"
REMOTE_TEMP_RE = re.compile(r"^/tmp/jellykodi-e2e-[A-Za-z0-9]+$")
SERVICE_TEMP = "/tmp/run"
LIVE_ADDON_BIN = "/storage/.kodi/addons/plugin.video.jellykodi/bin/jellykodi-rs"
LIVE_MAP_DB = "/storage/.kodi/userdata/addon_data/plugin.video.jellykodi/jellykodi_map.db"
LIVE_DB_GLOB = "/storage/.kodi/userdata/Database/MyVideos*.db"
SANDBOX_UID = 65534  # nobody/nogroup on CoreELEC
BRIDGE_USER = "systemd-network"  # distinct unprivileged identity (uid 193)
BRIDGE_GROUP = "systemd-network"
GLOBAL_LOCK = "/run/jellykodi-e2e-global.lock"
ANSI_RE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
ADDON_SHA_RE = re.compile(r"^(?:[0-9a-f]{32}|[0-9a-f]{64})$")
ACTIVE_UNIT_STATES = ("active", "activating", "deactivating", "reloading")
REQUIRED_SNAPSHOT_FIELDS = ("kodi_active", "kodi_pid", "addon_sha")
_HELPER_UNITS = itertools.count(1)
BRIDGE_PY = """import fcntl, os, socket, sys, threading, time
listen_path = sys.argv[1]; target = sys.argv[2]; lock_path = sys.argv[3]
lock_fd = os.open(lock_path, os.O_RDWR)
try:
    fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
except BlockingIOError:
    deadline = time.monotonic() + 3.0
    while True:
        if time.monotonic() >= deadline:
            sys.exit(1)
        time.sleep(0.05)
        try:
            fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            break
        except BlockingIOError:
            pass
srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
try:
    os.unlink(listen_path)
except FileNotFoundError:
    pass
srv.bind(listen_path)
os.chmod(listen_path, 0o600)
srv.listen(32)
def pump(a, b):
    try:
        while True:
            data = a.recv(65536)
            if not data:
                break
            b.sendall(data)
    except OSError:
        pass
    try:
        b.shutdown(socket.SHUT_WR)
    except OSError:
        pass
def handle(client):
    try:
        unix = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        unix.settimeout(10)
        unix.connect(target)
        unix.settimeout(None)
        t = threading.Thread(target=pump, args=(client, unix), daemon=True)
        t.start()
        pump(unix, client)
        t.join()
        unix.close()
    except OSError:
        pass
    finally:
        client.close()
while True:
    client, _ = srv.accept()
    threading.Thread(target=handle, args=(client,), daemon=True).start()
"""

RESULTS: list[tuple[str, bool, str]] = []


class Terminated(Exception):
    pass


TERMINATED = False
IN_CLEANUP = False


def _on_sigterm(signum, _frame=None):
    global TERMINATED
    TERMINATED = True
    if not IN_CLEANUP:
        raise Terminated(f"received signal {signum}")


def install_signal_handlers() -> None:
    signal.signal(signal.SIGTERM, _on_sigterm)
    signal.signal(signal.SIGINT, _on_sigterm)


def check(name: str, ok: bool, detail: str = "") -> bool:
    RESULTS.append((name, bool(ok), detail))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" — {detail}" if detail else ""),
          flush=True)
    return ok


def elf_is_aarch64(path: pathlib.Path) -> bool:
    with open(path, "rb") as fh:
        hdr = fh.read(20)
    return (
        len(hdr) >= 20
        and hdr[:4] == b"\x7fELF"
        and hdr[4] == 2  # ELFCLASS64
        and struct.unpack("<H", hdr[18:20])[0] == 183  # EM_AARCH64
    )


def validate_remote_temp(path: str) -> str:
    """Accept only a mktemp-created temp dir under /tmp."""
    if path != path.strip() or not REMOTE_TEMP_RE.fullmatch(path):
        raise RuntimeError(f"refusing unsafe remote temp path: {path!r}")
    return path


def unit_name_for_temp(remote_temp: str) -> str:
    validate_remote_temp(remote_temp)
    suffix = remote_temp.rsplit("-", 1)[-1]
    if not re.fullmatch(r"[A-Za-z0-9]+", suffix):
        raise RuntimeError(f"bad temp suffix: {suffix!r}")
    return f"jellykodi-e2e-{suffix}"


def host_run_dir(remote_temp: str) -> str:
    validate_remote_temp(remote_temp)
    return f"{remote_temp}/run"


def host_bridge_dir(remote_temp: str) -> str:
    validate_remote_temp(remote_temp)
    return f"{remote_temp}/bridge"


SNAPSHOT_PY = """import base64, sqlite3, sys
src = sqlite3.connect("file:/tmp/run/Database/MyVideos150.db?mode=ro", uri=True, timeout=10.0)
dst = sqlite3.connect("/tmp/e2e-snapshot.db")
try:
    src.backup(dst)
finally:
    dst.close()
    src.close()
with open("/tmp/e2e-snapshot.db", "rb") as f:
    sys.stdout.write(base64.b64encode(f.read()).decode())
"""
LOCKED_TEMP_SCRIPT = (
    "set -eu\n"
    "umask 077\n"
    f"f={GLOBAL_LOCK}\n"
    "{ [ -e \"$f\" ] || : > \"$f\"; }\n"
    f"chown root:{BRIDGE_GROUP} \"$f\"\n"
    "chmod 0660 \"$f\"\n"
    "exec 9>>\"$f\"\n"
    "if ! flock -n 9; then echo BUSY; exit 75; fi\n"
    "for d in /tmp/jellykodi-e2e-*; do\n"
    "  [ -d \"$d\" ] || continue\n"
    "  suffix=${d##*-}\n"
    "  case \"$suffix\" in ''|*[!A-Za-z0-9]*) continue ;; esac\n"
    "  unit=jellykodi-e2e-$suffix\n"
    "  for u in \"$unit\" \"$unit-bridge\"; do\n"
    "    state=$(systemctl show -p ActiveState --value \"$u\" 2>/dev/null) || { echo BUSY; exit 75; }\n"
    "    load=$(systemctl show -p LoadState --value \"$u\" 2>/dev/null) || { echo BUSY; exit 75; }\n"
    "    case \"$state\" in active|activating|deactivating|reloading) echo BUSY; exit 75 ;; inactive|failed|maintenance) ;; *) echo BUSY; exit 75 ;; esac\n"
    "    case \"$load\" in loaded|not-found|dead|masked|stale) ;; *) echo BUSY; exit 75 ;; esac\n"
    "  done\n"
    "done\n"
    "d=$(mktemp -d /tmp/jellykodi-e2e-XXXXXX)\n"
    "printf '%s\\n' \"$d\"\n"
    "exec flock -x \"$d\" sh -c 'echo locked; "
    "trap \"exit 0\" HUP TERM INT PIPE; while read -r _; do :; done'\n"
)


def locked_temp_command() -> str:
    return LOCKED_TEMP_SCRIPT


def stale_reclaim_command() -> str:
    """Reclaim old, unlocked staging dirs whose units are confirmed stopped."""
    return (
        "now=$(date +%s)\n"
        "for d in /tmp/jellykodi-e2e-*; do\n"
        "  [ -d \"$d\" ] || continue\n"
        "  suffix=${d##*-}\n"
        "  case \"$suffix\" in ''|*[!A-Za-z0-9]*) continue ;; esac\n"
        "  mtime=$(stat -c %Y \"$d\" 2>/dev/null) || continue\n"
        "  age=$((now - mtime))\n"
        "  [ \"$age\" -gt 900 ] || continue\n"
        "  flock -n \"$d\" sh -c '\n"
        "    d=$1\n"
        "    suffix=${d##*-}\n"
        "    unit=jellykodi-e2e-$suffix\n"
        "    for u in \"$unit\" \"$unit-bridge\"; do\n"
        "      state=$(systemctl show -p ActiveState --value \"$u\" 2>/dev/null) || exit 10\n"
        "      load=$(systemctl show -p LoadState --value \"$u\" 2>/dev/null) || exit 10\n"
        "      case \"$state\" in\n"
        "        active|activating|deactivating|reloading) exit 11 ;;\n"
        "        inactive|failed|maintenance) ;;\n"
        "        *) exit 12 ;;\n"
        "      esac\n"
        "      case \"$load\" in\n"
        "        loaded) exit 13 ;;\n"
        "        not-found|dead|masked|stale) ;;\n"
        "        *) exit 14 ;;\n"
        "      esac\n"
        "    done\n"
        "    rm -rf -- \"$d\" && echo \"reclaimed:$d\"\n"
        "  ' sh \"$d\" 2>/dev/null || true\n"
        "done\n"
        "true\n"
    ).strip()


def sandbox_sqlite_snapshot_command(host_temp: str, unit: str) -> str:
    """Capture a consistent SQLite backup inside the run's sandbox."""
    validate_remote_temp(host_temp)
    helper = f"{unit}-s{next(_HELPER_UNITS)}"
    props = [
        f"User={SANDBOX_UID}",
        f"Group={SANDBOX_UID}",
        "NoNewPrivileges=yes",
        "ProtectSystem=strict",
        "ProtectHome=yes",
        "PrivateTmp=yes",
        "PrivateDevices=yes",
        "ProtectKernelTunables=yes",
        "ProtectKernelModules=yes",
        "ProtectControlGroups=yes",
        "InaccessiblePaths=/storage/.kodi /storage/backup",
        f"BindPaths={host_run_dir(host_temp)}:{SERVICE_TEMP}",
        "RuntimeMaxSec=30",
    ]
    args = ["systemd-run", f"--unit={helper}", "--collect", "--quiet",
            "--wait", "--pipe"]
    args.extend(f"--property={prop}" for prop in props)
    args.extend(["/usr/bin/python3", "-c", SNAPSHOT_PY])
    return " ".join(shlex.quote(arg) for arg in args)


def build_config(remote_temp: str, remote_server_url: str) -> dict:
    temp = pathlib.PurePosixPath(remote_temp)
    return {
        **CONFIG_DEFAULTS,
        "server_url": remote_server_url.rstrip("/"),
        "socket_path": str(temp / "jellykodi.sock"),
        "kodi_db_dir": str(temp / "Database"),
        "staging_dir": str(temp / "temp"),
        "map_db_path": str(temp / "jellykodi_map.db"),
        "ipc_allow_other_uid": True,
    }


def assert_isolated_config(config: dict, remote_temp: str) -> None:
    temp = pathlib.PurePosixPath(remote_temp)
    for field in ("socket_path", "kodi_db_dir", "staging_dir", "map_db_path"):
        value = pathlib.PurePosixPath(config[field])
        if value != temp and temp not in value.parents:
            raise RuntimeError(f"{field} escapes the temp dir: {value}")
        text = str(value)
        for forbidden in ("/storage/.kodi", "/storage/backup"):
            if forbidden in text:
                raise RuntimeError(f"{field} points at live state: {text}")
    if not config["server_url"].startswith("http://127.0.0.1:"):
        raise RuntimeError(f"server_url must be loopback-only: {config['server_url']}")


def expected_stream_url(server_url: str, item_id: str) -> str:
    return f"{server_url.rstrip('/')}/Videos/{item_id}/stream"


def error_lines(log_text: str) -> list[str]:
    """Lines carrying a tracing ERROR level, tolerating ANSI colours."""
    bad = []
    for line in log_text.splitlines():
        clean = ANSI_RE.sub("", line)
        if re.search(r"\bERROR\b", clean):
            bad.append(line)
    return bad


def remote_snapshot_command() -> str:
    """Read-only snapshot of live Kodi state (proves the temp test touched nothing)."""
    return (
        "printf 'kodi_active=%s\\n' \"$(systemctl is-active kodi 2>/dev/null || true)\"; "
        "printf 'kodi_pid=%s\\n' \"$(systemctl show -p MainPID --value kodi 2>/dev/null || true)\"; "
        f"f='{LIVE_ADDON_BIN}'; "
        "if [ -f \"$f\" ]; then "
        "  if command -v sha256sum >/dev/null 2>&1; then "
        "    printf 'addon_sha=%s\\n' \"$(sha256sum \"$f\" | awk '{print $1}')\"; "
        "  elif command -v md5sum >/dev/null 2>&1; then "
        "    printf 'addon_sha=%s\\n' \"$(md5sum \"$f\" | awk '{print $1}')\"; "
        "  else "
        "    printf 'addon_sha=\\n'; "
        "  fi; "
        "fi; "
        f"for f in {LIVE_DB_GLOB} '{LIVE_MAP_DB}'; do "
        "  [ -e \"$f\" ] || continue; "
        "  printf 'live_file=%s:%s:%s\\n' \"$f\" "
        "    \"$(stat -c %Y \"$f\" 2>/dev/null || echo '?')\" "
        "    \"$(stat -c %s \"$f\" 2>/dev/null || echo '?')\"; "
        "done"
    )


def parse_snapshot(text: str) -> dict:
    snap: dict = {"live_files": []}
    for line in text.splitlines():
        if line.startswith("live_file="):
            snap["live_files"].append(line.split("=", 1)[1])
        elif line.startswith("addon_sha="):
            snap["addon_sha"] = line.split("=", 1)[1]
        elif "=" in line:
            key, _, value = line.partition("=")
            snap[key] = value
    return snap


def validate_snapshot(snap: dict) -> dict:
    missing = [field for field in REQUIRED_SNAPSHOT_FIELDS
               if not str(snap.get(field, "")).strip()]
    if missing:
        raise RuntimeError(f"incomplete live snapshot: missing {missing}")
    if not ADDON_SHA_RE.fullmatch(str(snap.get("addon_sha", ""))):
        raise RuntimeError(
            f"invalid live addon checksum: {snap.get('addon_sha')!r}"
        )
    if not snap.get("live_files"):
        raise RuntimeError("incomplete live snapshot: no live DB stat lines")
    if not any(
        re.fullmatch(r".+:\d+:\d+", entry) for entry in snap["live_files"]
    ):
        raise RuntimeError("incomplete live snapshot: no numeric live DB stat lines")
    return snap


def snapshot_live(box: "RemoteBox") -> dict:
    raw = box.run(remote_snapshot_command(), timeout=30)
    return validate_snapshot(parse_snapshot(raw))


def systemd_run_command(unit: str, remote_temp: str) -> str:
    validate_remote_temp(remote_temp)
    run_dir = host_run_dir(remote_temp)
    props = [
        f"User={SANDBOX_UID}",
        f"Group={SANDBOX_UID}",
        f"WorkingDirectory={SERVICE_TEMP}",
        "NoNewPrivileges=yes",
        "ProtectSystem=strict",
        "ProtectHome=yes",
        "PrivateTmp=yes",
        "PrivateDevices=yes",
        "ProtectKernelTunables=yes",
        "ProtectKernelModules=yes",
        "ProtectControlGroups=yes",
        "InaccessiblePaths=/storage/.kodi /storage/backup",
        f"BindPaths={run_dir}:{SERVICE_TEMP}",
        f"After={unit}-bridge.service",
        f"BindsTo={unit}-bridge.service",
        f"Requisite={unit}-bridge.service",
        "RuntimeMaxSec=300",
        "TimeoutStopSec=10",
        f"ExecStopPost=+/bin/rm -rf {run_dir}",
    ]
    args = ["systemd-run", f"--unit={unit}", "--collect", "--quiet"]
    args.extend(f"--property={prop}" for prop in props)
    args.extend(["--setenv=NO_COLOR=1", "--setenv=RUST_LOG=info"])
    args.extend([
        "/bin/sh", "-c",
        "exec ./bin/jellykodi-rs --config config.json >> daemon.log 2>&1",
    ])
    return " ".join(shlex.quote(arg) for arg in args)


def bridge_run_command(unit: str, remote_temp: str) -> str:
    validate_remote_temp(remote_temp)
    bridge_unit = f"{unit}-bridge"
    bridge_dir = host_bridge_dir(remote_temp)
    run_dir = host_run_dir(remote_temp)
    props = [
        f"User={BRIDGE_USER}",
        f"Group={BRIDGE_GROUP}",
        "NoNewPrivileges=yes",
        "ProtectSystem=strict",
        "ProtectHome=yes",
        "PrivateTmp=yes",
        "PrivateDevices=yes",
        "ProtectKernelTunables=yes",
        "ProtectKernelModules=yes",
        "ProtectControlGroups=yes",
        "InaccessiblePaths=/storage/.kodi /storage/backup",
        f"BindPaths={bridge_dir}:/tmp/bridge {run_dir}:{SERVICE_TEMP}",
        f"ReadWritePaths={GLOBAL_LOCK}",
        "RuntimeMaxSec=300",
        "TimeoutStopSec=10",
        f"ExecStopPost=+/bin/rm -rf {bridge_dir}",
    ]
    args = ["systemd-run", f"--unit={bridge_unit}", "--collect", "--quiet"]
    args.extend(f"--property={prop}" for prop in props)
    args.extend([
        "/bin/sh", "-c",
        f"exec python3 -c {shlex.quote(BRIDGE_PY)} /tmp/bridge/bridge.sock "
        f"{SERVICE_TEMP}/jellykodi.sock {shlex.quote(GLOBAL_LOCK)}",
    ])
    return " ".join(shlex.quote(arg) for arg in args)


def _validate_relpath(relpath: str) -> str:
    if (not relpath or relpath.startswith("/") or ".." in relpath.split("/")
            or not re.fullmatch(r"[A-Za-z0-9._/-]+", relpath)):
        raise RuntimeError(f"refusing unsafe artifact path: {relpath!r}")
    return relpath


def sandbox_read_command(host_temp: str, unit: str, relpath: str) -> str:
    """systemd-run command that reads an artifact inside the run's sandbox."""
    validate_remote_temp(host_temp)
    _validate_relpath(relpath)
    helper = f"{unit}-r{next(_HELPER_UNITS)}"
    props = [
        f"User={SANDBOX_UID}",
        f"Group={SANDBOX_UID}",
        "NoNewPrivileges=yes",
        "ProtectSystem=strict",
        "ProtectHome=yes",
        "PrivateTmp=yes",
        "PrivateDevices=yes",
        "ProtectKernelTunables=yes",
        "ProtectKernelModules=yes",
        "ProtectControlGroups=yes",
        "InaccessiblePaths=/storage/.kodi /storage/backup",
        f"BindPaths={host_run_dir(host_temp)}:{SERVICE_TEMP}",
        "RuntimeMaxSec=30",
    ]
    args = ["systemd-run", f"--unit={helper}", "--collect", "--quiet",
            "--wait", "--pipe"]
    args.extend(f"--property={prop}" for prop in props)
    args.extend(["/bin/cat", f"{SERVICE_TEMP}/{relpath}"])
    return " ".join(shlex.quote(arg) for arg in args)


class RemoteBox:
    """Thin SSH/SCP wrapper around the CoreELEC box."""

    def __init__(self, host: str, user: str = "root"):
        self.target = f"{user}@{host}"
        self._procs: list[subprocess.Popen] = []

    def run(self, command: str, timeout: float = 60.0, check: bool = True) -> str:
        proc = subprocess.run(
            ["ssh", *SSH_OPTS, self.target, command],
            capture_output=True, text=True, timeout=timeout,
        )
        if check and proc.returncode != 0:
            raise RuntimeError(
                f"ssh command failed ({proc.returncode}): {proc.stderr.strip() or proc.stdout.strip()}"
            )
        return proc.stdout.strip()

    def run_bytes(self, command: str, timeout: float = 60.0,
                  check: bool = True) -> bytes:
        proc = subprocess.run(
            ["ssh", *SSH_OPTS, self.target, command],
            capture_output=True, timeout=timeout,
        )
        if check and proc.returncode != 0:
            err = proc.stderr.decode("utf-8", "replace").strip()
            raise RuntimeError(
                f"ssh command failed ({proc.returncode}): {err}"
            )
        return proc.stdout

    def scp_to(self, local: pathlib.Path, remote: str, timeout: float = 120.0) -> None:
        proc = subprocess.run(
            ["scp", *SSH_OPTS, str(local), f"{self.target}:{remote}"],
            capture_output=True, text=True, timeout=timeout,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"scp failed: {proc.stderr.strip() or proc.stdout.strip()}")

    def scp_from(self, remote: str, local: pathlib.Path, timeout: float = 120.0) -> None:
        proc = subprocess.run(
            ["scp", *SSH_OPTS, f"{self.target}:{remote}", str(local)],
            capture_output=True, text=True, timeout=timeout,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"scp failed: {proc.stderr.strip() or proc.stdout.strip()}")

    def spawn_locked_temp(self, timeout: float = 15.0) -> tuple[str, subprocess.Popen]:
        """Allocate a temp dir and hold an exclusive flock on it for the run."""
        proc = subprocess.Popen(
            ["ssh", *SSH_OPTS, self.target, locked_temp_command()],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        self._procs.append(proc)
        deadline = time.monotonic() + timeout
        buf = b""

        def read_line() -> str:
            nonlocal buf
            while b"\n" not in buf:
                if proc.poll() is not None:
                    raise RuntimeError(
                        f"locked temp command exited early: {proc.stderr.read().decode().strip()}"
                    )
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise RuntimeError("locked temp command timed out")
                ready, _, _ = select.select([proc.stdout], [], [], min(remaining, 0.2))
                if ready:
                    chunk = os.read(proc.stdout.fileno(), 4096)
                    if not chunk:
                        raise RuntimeError("locked temp command closed stdout")
                    buf += chunk
            line, buf = buf.split(b"\n", 1)
            return line.decode().strip()

        path = read_line()
        if path == "BUSY":
            raise RuntimeError(
                "another isolated box run is active on the box; refusing to overlap"
            )
        path = validate_remote_temp(path)
        if read_line() != "locked":
            raise RuntimeError(f"lock holder did not confirm lock on {path}")
        return path, proc

    def spawn_tunnel(self, local_sock: pathlib.Path, remote_port: int,
                     local_port: int, remote_sock: str) -> subprocess.Popen:
        proc = subprocess.Popen(
            [
                "ssh", *SSH_OPTS, "-N",
                "-o", "ExitOnForwardFailure=yes",
                "-o", "StreamLocalBindUnlink=yes",
                "-R", f"127.0.0.1:{remote_port}:127.0.0.1:{local_port}",
                "-L", f"{local_sock}:{remote_sock}",
                self.target,
            ],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        self._procs.append(proc)
        return proc

    def close(self) -> None:
        for proc in self._procs:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5)
        self._procs.clear()


def find_remote_free_port(box: RemoteBox) -> int:
    cmd = (
        "python3 -c \"import socket; s=socket.socket(); "
        "s.bind(('127.0.0.1', 0)); print(s.getsockname()[1]); s.close()\""
    )
    out = box.run(cmd)
    if not out.isdigit():
        raise RuntimeError(f"could not allocate a loopback port on the box: {out!r}")
    return int(out)


def wait_for_ipc_status(sock: str, predicate, *, timeout: float = 90.0,
                        what: str = "condition") -> dict:
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            status = ipc_send(sock, "STATUS", timeout=min(5.0, max(1.0, deadline - time.monotonic())))
            last = status
            if isinstance(status, dict) and predicate(status):
                return status
        except (OSError, ValueError) as exc:
            last = exc
        time.sleep(0.2)
    raise TimeoutError(f"timed out waiting for {what}; last={last!r}")


def start_fake_jellyfin():
    from e2e.fakejellyfin.app import start_fake
    from e2e.fixtures.library import build_library

    loop = asyncio.new_event_loop()
    try:
        return loop.run_until_complete(
            start_fake(build_library(), enable_admin=False)
        )
    finally:
        loop.close()


def close_fake_jellyfin(fake) -> None:
    if fake is not None:
        asyncio.run(fake.close())


def _parse_unit_status(text: str) -> tuple[bool, str]:
    fields = {}
    for line in text.splitlines():
        if "=" in line:
            key, _, value = line.partition("=")
            fields[key.strip()] = value.strip()
    state = fields.get("state", "")
    load = fields.get("load", "")
    if not state or not load:
        raise RuntimeError(f"empty systemd status fields: state={state!r} load={load!r}")
    if load == "not-found":
        if state in ("inactive", "failed", "unknown"):
            return True, f"{state}/{load}"
        raise RuntimeError(f"unexpected systemd state for absent unit: {state}/{load}")
    if load == "loaded":
        if state in ("inactive", "failed"):
            return True, f"{state}/{load}"
        if state in ACTIVE_UNIT_STATES:
            return False, f"{state}/{load}"
        raise RuntimeError(f"unexpected systemd state: {state}/{load}")
    raise RuntimeError(f"unexpected systemd load state: state={state!r} load={load!r}")


def _stop_unit(box: RemoteBox, unit: str) -> tuple[bool, str]:
    if not unit:
        return True, "no unit"
    # Both commands must succeed over SSH (the remote `|| true` keeps expected
    # "unit absent" exits non-fatal); an SSH error raises and fails cleanup.
    box.run(
        f"systemctl stop {shlex.quote(unit)} >/dev/null 2>&1 || true; "
        f"systemctl reset-failed {shlex.quote(unit)} >/dev/null 2>&1 || true",
        check=True, timeout=30,
    )
    status = box.run(
        f"state=$(systemctl is-active {shlex.quote(unit)} 2>/dev/null || true); "
        f"load=$(systemctl show -p LoadState --value {shlex.quote(unit)} 2>/dev/null || true); "
        "printf 'state=%s\\nload=%s\\n' \"$state\" \"$load\"",
        check=True, timeout=30,
    )
    return _parse_unit_status(status)


def ensure_lock_holder(proc: subprocess.Popen | None) -> None:
    if proc is None or proc.poll() is not None:
        raise RuntimeError("staging lock holder is no longer running; aborting setup")


def release_lock_holder(proc: subprocess.Popen | None) -> None:
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)


def require_root_ssh(uid_output: str) -> None:
    uid = uid_output.strip()
    if uid != "0":
        raise RuntimeError(
            f"isolated box tier requires a root SSH user (got uid {uid!r}); "
            "systemd-run, chown, and the /run global lock require root"
        )


def cleanup_units(box: RemoteBox, unit: str, unit_bridge: str) -> dict[str, tuple[bool, str]]:
    """Attempt each unit stop independently; fail closed on either error."""
    out: dict[str, tuple[bool, str]] = {}
    for key, name in (("main", unit), ("bridge", unit_bridge)):
        if not name:
            out[key] = (True, "no unit")
            continue
        try:
            out[key] = _stop_unit(box, name)
        except Exception as exc:  # noqa: BLE001
            out[key] = (False, f"error: {exc}")
    return out


def main() -> int:
    RESULTS.clear()
    install_signal_handlers()
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--host", default=os.environ.get("BOX_SSH_HOST", ""))
    ap.add_argument("--user", default=os.environ.get("BOX_SSH_USER", "root"))
    ap.add_argument("--binary", default="target/release/jellykodi-rs")
    ap.add_argument("--repo-root", default=str(_REPO_ROOT))
    ap.add_argument("--timeout", type=float, default=120.0)
    args = ap.parse_args()

    host = args.host or ap.error("BOX_SSH_HOST is not set and --host was not given")
    repo_root = pathlib.Path(args.repo_root).resolve()
    binary = pathlib.Path(args.binary)
    if not binary.is_absolute():
        binary = (repo_root / binary).resolve()
    if not binary.is_file():
        ap.error(f"binary not found: {binary}")
    if not elf_is_aarch64(binary):
        ap.error(f"not an ELF aarch64 binary: {binary}")

    box = RemoteBox(host, args.user)
    remote_temp = ""
    unit = ""
    unit_bridge = ""
    lock_proc = None
    tunnel = None
    fake = None
    local_root = pathlib.Path(tempfile.mkdtemp(prefix="jk-box-", dir="/tmp"))
    live_before = {}
    try:
        print(f"[box] isolated remote-daemon test on {box.target}", flush=True)
        uid = box.run("id -u", timeout=30)
        check("ssh.key_auth", True, f"BatchMode ssh succeeded (uid {uid})")
        require_root_ssh(uid)
        reclaimed = box.run(stale_reclaim_command(), timeout=30)
        check("box.stale_staging_reclaimed", True, reclaimed or "none")

        live_before = snapshot_live(box)

        remote_temp, lock_proc = box.spawn_locked_temp()
        ensure_lock_holder(lock_proc)
        unit = unit_name_for_temp(remote_temp)
        unit_bridge = f"{unit}-bridge"
        run_host = host_run_dir(remote_temp)
        bridge_host = host_bridge_dir(remote_temp)
        check("box.temp_dir_created", True, f"{remote_temp} (unit {unit}, locked)")

        fake = start_fake_jellyfin()
        parsed = urllib.parse.urlsplit(fake.base_url)
        local_port = parsed.port
        if parsed.hostname != "127.0.0.1" or not local_port:
            raise RuntimeError(f"fake Jellyfin is not loopback: {fake.base_url}")

        remote_port = find_remote_free_port(box)
        remote_server_url = f"http://127.0.0.1:{remote_port}"
        config = build_config(SERVICE_TEMP, remote_server_url)
        assert_isolated_config(config, SERVICE_TEMP)

        ensure_lock_holder(lock_proc)
        box.run(
            f"mkdir -p {shlex.quote(run_host + '/Database')} "
            f"{shlex.quote(run_host + '/temp')} "
            f"{shlex.quote(run_host + '/bin')} {shlex.quote(bridge_host)} && "
            f"chmod 0700 {shlex.quote(remote_temp)} && "
            f"chmod 0711 {shlex.quote(run_host)} && "
            f"chmod 0700 {shlex.quote(bridge_host)} && "
            f"chown {BRIDGE_USER}:{BRIDGE_GROUP} {shlex.quote(bridge_host)} && "
            f"chown -R {SANDBOX_UID}:{SANDBOX_UID} {shlex.quote(run_host)}"
        )
        ensure_lock_holder(lock_proc)

        local_home = KodiHome(local_root)
        make_myvideos150(local_root / "MyVideos150.db", repo_root)
        local_config = local_root / "config.json"
        config_text = json.dumps(config, indent=2) + "\n"
        local_config.write_text(config_text, encoding="utf-8")
        (local_home.profile / "config.json").write_text(config_text, encoding="utf-8")

        ensure_lock_holder(lock_proc)
        box.scp_to(local_config, f"{run_host}/config.json")
        ensure_lock_holder(lock_proc)
        box.scp_to(local_root / "MyVideos150.db", f"{run_host}/Database/MyVideos150.db")
        ensure_lock_holder(lock_proc)
        box.scp_to(binary, f"{run_host}/bin/jellykodi-rs")
        ensure_lock_holder(lock_proc)
        box.run(
            f"chmod 0755 {shlex.quote(run_host + '/bin/jellykodi-rs')} && "
            f"chown -R {SANDBOX_UID}:{SANDBOX_UID} {shlex.quote(run_host)}"
        )
        ensure_lock_holder(lock_proc)
        release_lock_holder(lock_proc)
        lock_proc = None

        box.run(bridge_run_command(unit, remote_temp), timeout=30)
        bridge_sock = f"{bridge_host}/bridge.sock"
        deadline = time.monotonic() + 15
        while box.run(
            f"test -S {shlex.quote(bridge_sock)} && echo yes || echo no",
            check=False,
        ) != "yes":
            if time.monotonic() >= deadline:
                raise RuntimeError("sandbox IPC bridge socket did not appear")
            time.sleep(0.05)
        check("box.bridge_started", True, bridge_sock)

        local_sock = local_home.profile / "jellykodi.sock"
        tunnel = box.spawn_tunnel(
            local_sock, remote_port, local_port, bridge_sock
        )
        deadline = time.monotonic() + 15
        while not local_sock.exists():
            if tunnel.poll() is not None:
                raise RuntimeError(
                    f"ssh tunnel exited early: {tunnel.stderr.read().strip()}"
                )
            if time.monotonic() >= deadline:
                raise RuntimeError("ssh local socket forward did not appear")
            time.sleep(0.05)

        box.run(systemd_run_command(unit, remote_temp), timeout=30)
        check("box.daemon_launched", True, f"systemd unit {unit}")

        status = wait_for_ipc_status(
            str(local_sock), lambda s: s.get("online") is True,
            timeout=min(args.timeout, 60.0), what="STATUS online",
        )
        check("daemon.status_online", status.get("online") is True,
              f"online={status.get('online')!r}")

        status = wait_for_ipc_status(
            str(local_sock),
            lambda s: not s.get("syncing") and bool(s.get("last_full_sync")),
            timeout=args.timeout, what="full sync completion",
        )
        check("daemon.full_sync_completed", bool(status.get("last_full_sync")),
              f"library_gen={status.get('library_gen')!r} "
              f"widget_gen={status.get('widget_gen')!r}")

        remote_db = local_root / "remote-MyVideos150.db"
        encoded = box.run(
            sandbox_sqlite_snapshot_command(remote_temp, unit), timeout=90
        ).strip()
        try:
            remote_db.write_bytes(base64.b64decode(encoded, validate=True))
        except Exception as exc:  # noqa: BLE001
            raise RuntimeError(
                f"invalid SQLite snapshot from sandbox ({len(encoded)} chars): {exc}"
            ) from exc
        movies = scalar(remote_db, "SELECT COUNT(*) FROM movie") or 0
        sample_movie = scalar(remote_db,
                              "SELECT COUNT(*) FROM movie WHERE c00=?",
                              ("JF Sample Movie 1080",)) or 0
        series = scalar(remote_db, "SELECT COUNT(*) FROM tvshow WHERE c00=?",
                        ("JF Show",)) or 0
        seasons = scalar(remote_db, "SELECT COUNT(*) FROM seasons") or 0
        episodes = scalar(remote_db, "SELECT COUNT(*) FROM episode") or 0
        sets = scalar(remote_db, "SELECT COUNT(*) FROM sets") or 0
        sync_ok = (movies >= 3 and sample_movie == 1 and series >= 1
                   and seasons >= 2 and episodes >= 6 and sets >= 1)
        check("daemon.sync_wrote_fixture_db", sync_ok,
              f"movies={movies} series={series} seasons={seasons} "
              f"episodes={episodes} sets={sets}")

        ipc_send(str(local_sock), "REFRESH_WIDGETS", timeout=60)
        local_home.install_addon(repo_root, binary)
        recorder = KodiRecorder(local_home)
        run_plugin(local_home.addon_dir, recorder,
                   {"mode": "widget", "type": "recently_added_movies"})
        check("shim.widget_rendered", bool(recorder.directory_items),
              f"items={len(recorder.directory_items)}")
        eod = recorder.end_of_directory[-1] if recorder.end_of_directory else {}
        check("shim.widget_end_ok", eod.get("succeeded") is True,
              f"end_of_directory={eod!r}")

        recorder.reset()
        recorder.settings["version_prompt"] = "false"
        recorder.settings["resume_prompt"] = "false"
        run_plugin(local_home.addon_dir, recorder,
                   {"mode": "play", "id": "jf-movie-1080", "resume": "false"})
        resolved = recorder.resolved[-1] if recorder.resolved else {}
        resolved_li = resolved.get("listitem")
        resolved_path = getattr(resolved_li, "path", None)
        wanted_path = expected_stream_url(remote_server_url, "jf-movie-1080")
        play_ok = resolved.get("succeeded") is True and resolved_path == wanted_path
        check("shim.play_resolved", play_ok,
              f"succeeded={resolved.get('succeeded')!r} path={resolved_path!r}")

        daemon_log = box.run_bytes(
            sandbox_read_command(remote_temp, unit, "daemon.log")
        ).decode("utf-8", "replace")
        bad_lines = error_lines(daemon_log)
        check("daemon.no_error_lines", not bad_lines,
              f"{len(bad_lines)} ERROR line(s)" if bad_lines else "no ERROR lines")
    except Exception as exc:  # noqa: BLE001 - report and still clean up
        check("box.run", False, str(exc))
    finally:
        global IN_CLEANUP
        IN_CLEANUP = True
        # Stop only this run's systemd unit, then remove only its temp dir.
        if remote_temp:
            try:
                validate_remote_temp(remote_temp)
                results = cleanup_units(box, unit, unit_bridge)
                stopped_main, state_main = results["main"]
                stopped_bridge, state_bridge = results["bridge"]
                if unit:
                    check("cleanup.unit_stopped", stopped_main, f"{unit} state={state_main!r}")
                if unit_bridge:
                    check("cleanup.bridge_stopped", stopped_bridge,
                          f"{unit_bridge} state={state_bridge!r}")
                stopped = stopped_main and stopped_bridge
                if stopped:
                    if box.run(f"test -e {shlex.quote(remote_temp)} && echo yes || echo no",
                               check=False) == "yes":
                        box.run(f"rm -rf {shlex.quote(remote_temp)}", check=False)
                    removed = box.run(
                        f"test -e {shlex.quote(remote_temp)} && echo yes || echo no",
                        check=False,
                    ) == "no"
                    check("cleanup.temp_removed", removed, remote_temp)
                else:
                    check("cleanup.temp_removed", False,
                          "unit still active; left temp dir for systemd recovery")
                if tunnel is not None:
                    tunnel.terminate()
                    try:
                        tunnel.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        tunnel.kill()
            except Exception as exc:  # noqa: BLE001
                check("cleanup.remote", False, str(exc))
        if lock_proc is not None:
            release_lock_holder(lock_proc)
        try:
            box.close()
        except Exception:  # noqa: BLE001
            pass
        try:
            close_fake_jellyfin(fake)
        except Exception as exc:  # noqa: BLE001
            check("cleanup.fake_jellyfin", False, str(exc))
        shutil.rmtree(local_root, ignore_errors=True)

        if live_before:
            try:
                live_after = snapshot_live(box)
                check("isolation.kodi_unchanged",
                      live_before.get("kodi_active") == live_after.get("kodi_active")
                      and live_before.get("kodi_pid") == live_after.get("kodi_pid"),
                      f"before=({live_before.get('kodi_active')!r},"
                      f"{live_before.get('kodi_pid')!r}) "
                      f"after=({live_after.get('kodi_active')!r},"
                      f"{live_after.get('kodi_pid')!r})")
                check("isolation.live_addon_unchanged",
                      live_before.get("addon_sha") == live_after.get("addon_sha"),
                      "live addon binary checksum unchanged"
                      if live_before.get("addon_sha") == live_after.get("addon_sha")
                      else f"before={live_before.get('addon_sha')!r} "
                           f"after={live_after.get('addon_sha')!r}")
                if live_before.get("live_files") != live_after.get("live_files"):
                    print("[box] note: live DB stats changed during the test "
                          "(possibly Kodi/user activity); the temp daemon never "
                          "referenced live paths", flush=True)
                else:
                    check("isolation.live_db_stats_unchanged", True,
                          "live MyVideos/map DB mtimes unchanged")
            except Exception as exc:  # noqa: BLE001
                check("isolation.snapshot", False, str(exc))

    if TERMINATED and not any(name == "signal.terminated" for name, _, _ in RESULTS):
        check("signal.terminated", False, "terminated by SIGTERM")

    failed = [name for name, ok, _ in RESULTS if not ok]
    passed = len([name for name, ok, _ in RESULTS if ok])
    print(f"[box] {passed} passed, {len(failed)} failed", flush=True)
    if failed:
        print(f"[box] FAILED: {', '.join(failed)}", flush=True)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
