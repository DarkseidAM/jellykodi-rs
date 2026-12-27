"""Build/locate the jellykodi-rs binary, write config.json, spawn the daemon
against a temp Kodi home + fake Jellyfin, and drive it over raw IPC."""

from __future__ import annotations

import json, os, pathlib, signal, subprocess, time

from .ipc import ipc_send

CONFIG_DEFAULTS = {
    "user_id": "u1",
    "access_token": "e2e-token",
    "device_id": "e2e-device",
    "device_name": "CoreELEC",
    "playback_timeout_secs": 5,
    "http_timeout_secs": 5,
    "sync_page_size": 25,
    "sync_concurrency": 4,
    "sync_concurrency_playing": 1,
    "cast_limit": 5,
    "kodisync_poll_secs": 1,
    "widget_now_timeout_secs": 20,
    "widget_prime_timeout_secs": 60,
    "ws_reconnect_initial_ms": 200,
    "ws_reconnect_max_ms": 2000,
    "reauth_initial_backoff_ms": 100,
    "reauth_max_backoff_ms": 1000,
    "kodisync_publish_delay_secs": 0,
}

BINARY_NAME = "jellykodi-rs"


def ensure_binary(repo_root: pathlib.Path) -> pathlib.Path:
    """Locate target/debug/jellykodi-rs, running `cargo build` if it is missing."""
    binary = repo_root / "target" / "debug" / BINARY_NAME
    if not binary.is_file():
        subprocess.run(["cargo", "build"], cwd=repo_root, check=True)
    if not binary.is_file():
        raise FileNotFoundError(f"cargo build did not produce {binary}")
    return binary


class Sidecar:
    """One running jellykodi-rs daemon pointed at a fake Jellyfin + temp Kodi home."""

    def __init__(
        self,
        binary: pathlib.Path,
        config_path: pathlib.Path,
        *,
        socket_path: str,
        profile_dir: pathlib.Path,
        kodi_db_dir: pathlib.Path,
        map_db_path: pathlib.Path,
        log_path: pathlib.Path,
        server_url: str,
        ipc_only: bool = False,
    ):
        self.socket_path = socket_path
        self.profile_dir = profile_dir
        self.kodi_db_dir = kodi_db_dir
        self.map_db_path = map_db_path
        self.log_path = log_path
        self.server_url = server_url
        self.config_path = config_path
        self.ipc_only = ipc_only
        self._log_fh = open(self.log_path, "ab", buffering=0)
        cmd = [str(binary), "--config", str(config_path)]
        if ipc_only:
            cmd.append("--ipc-only")
        env = os.environ.copy()
        env["RUST_LOG"] = "debug" if os.environ.get("E2E_VERBOSE") == "1" else "info"
        self._proc = subprocess.Popen(
            [str(c) for c in cmd],
            stdout=self._log_fh,
            stderr=subprocess.STDOUT,
            start_new_session=True,
            env=env,
        )

    def send(self, command: str, timeout: float = 30.0):
        """One raw IPC round-trip: send `command`, return the decoded JSON reply."""
        return ipc_send(self.socket_path, command, timeout)

    def wait_ready(self, timeout: float = 30.0) -> dict:
        """Poll STATUS until the daemon answers; raise with the daemon.log tail if not."""
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if not self.is_running():
                raise RuntimeError(
                    f"jellykodi-rs exited (code={self._proc.returncode}) before serving IPC; "
                    f"{self._log_tail()}"
                )
            try:
                reply = self.send("STATUS", timeout=min(5.0, timeout))
            except (OSError, ValueError):
                time.sleep(0.05)
                continue
            if isinstance(reply, dict) and reply.get("online"):
                return reply
            time.sleep(0.05)
        raise RuntimeError(f"jellykodi-rs not ready within {timeout:.0f}s; {self._log_tail()}")

    def is_running(self) -> bool:
        return self._proc.poll() is None

    def stop(self) -> None:
        """SIGTERM the daemon's process group, escalating to kill() on timeout."""
        if self.is_running():
            self._signal_group(signal.SIGTERM)
            try:
                self._proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.kill()
        self._close_log()

    def kill(self) -> None:
        """SIGKILL the daemon's process group and reap it."""
        if self.is_running():
            self._signal_group(signal.SIGKILL)
            try:
                self._proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                pass
        self._close_log()

    def _signal_group(self, sig: int) -> None:
        # start_new_session=True makes the daemon its own process group leader
        # (pgid == pid), so the whole group is cleaned up, not just the binary.
        try:
            os.killpg(self._proc.pid, sig)
        except OSError:
            try:
                self._proc.send_signal(sig)
            except OSError:
                pass

    def _close_log(self) -> None:
        if self._log_fh is not None:
            try:
                self._log_fh.close()
            finally:
                self._log_fh = None

    def _log_tail(self, max_lines: int = 40) -> str:
        try:
            text = self.log_path.read_text(errors="replace")
        except OSError:
            return f"(no daemon.log at {self.log_path})"
        tail = "\n".join(text.splitlines()[-max_lines:])
        return f"daemon.log tail ({self.log_path}):\n{tail}"


def build_sidecar(repo_root: pathlib.Path, kodi_home, fake_base_url: str, **overrides) -> Sidecar:
    """Write config.json for one Kodi home + fake server and spawn the daemon.

    Path fields are derived from `kodi_home`; `server_url` is the fake base URL
    with no trailing slash.  `**overrides` replace CONFIG_DEFAULTS entries, and
    `ipc_only=True` appends `--ipc-only` (no sync workers).
    """
    ipc_only = bool(overrides.pop("ipc_only", False))
    binary = ensure_binary(repo_root)
    server_url = fake_base_url.rstrip("/")
    config = {
        **CONFIG_DEFAULTS,
        "server_url": server_url,
        "socket_path": str(kodi_home.profile / "jellykodi.sock"),
        "kodi_db_dir": str(kodi_home.database),
        "staging_dir": str(kodi_home.temp),
        "map_db_path": str(kodi_home.profile / "jellykodi_map.db"),
        **overrides,
    }
    config_path = kodi_home.profile / "config.json"
    config_path.write_text(json.dumps(config, indent=2) + "\n", encoding="utf-8")
    return Sidecar(
        binary=binary,
        config_path=config_path,
        socket_path=config["socket_path"],
        profile_dir=kodi_home.profile,
        kodi_db_dir=pathlib.Path(config["kodi_db_dir"]),
        map_db_path=pathlib.Path(config["map_db_path"]),
        log_path=kodi_home.profile / "daemon.log",
        server_url=server_url,
        ipc_only=ipc_only,
    )
