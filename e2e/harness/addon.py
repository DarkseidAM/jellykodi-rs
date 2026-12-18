"""Headless addon loader: exec the real addon Python against the fake xbmc*.

default.py binds HANDLE and ADDON at import time, so every invocation MUST get
a fresh module load — load_addon_module execs a new module each call and is
never reused across invocations.

Task 10 adds ServiceRunner: the real service.py `run_service()` driven on a
daemon thread, with its REAL subprocess.Popen spawning jellykodi-rs so the
production spawn/adopt/restart paths are exercised end to end.
"""

import importlib.util, json, os, pathlib, socket, subprocess, sys, threading, time
from urllib.parse import urlencode

STUB_NAMES = ("xbmc", "xbmcaddon", "xbmcgui", "xbmcplugin", "xbmcvfs")

def load_addon_module(name, addon_dir, argv, recorder, listitem=None):
    from e2e.harness.kodi_stubs import configure
    configure(kodi_home=recorder.kodi_home, recorder=recorder)
    for stub in STUB_NAMES:
        sys.modules[stub] = importlib.import_module(f"e2e.harness.kodi_stubs.{stub}")
    sys.argv = list(argv)
    if listitem is not None:
        sys.listitem = listitem
    sys.path.insert(0, str(addon_dir))
    spec = importlib.util.spec_from_file_location(f"jellykodi_{name}", addon_dir / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module

def run_plugin(addon_dir, recorder, query, argv3="", handle=42):
    argv = ["plugin://plugin.video.jellykodi", str(handle), "?" + urlencode(query), argv3]
    module = load_addon_module("default", addon_dir, argv, recorder)
    try:
        module.main()
    except Exception:
        module._fail_dir()
    return module


def seed_service_config(kodi_home, server_url, **overrides) -> pathlib.Path:
    """Write profile/config.json for a service-spawned daemon pointed at the
    fake Jellyfin.  Reuses e2e.harness.sidecar's CONFIG_DEFAULTS and path
    layout (socket_path/kodi_db_dir/staging_dir/map_db_path), so a config this
    helper writes is byte-compatible with build_sidecar's."""
    from .sidecar import CONFIG_DEFAULTS

    config = {
        **CONFIG_DEFAULTS,
        "server_url": server_url.rstrip("/"),
        "socket_path": str(kodi_home.profile / "jellykodi.sock"),
        "kodi_db_dir": str(kodi_home.database),
        "staging_dir": str(kodi_home.temp),
        "map_db_path": str(kodi_home.profile / "jellykodi_map.db"),
        **overrides,
    }
    config_path = kodi_home.profile / "config.json"
    config_path.write_text(json.dumps(config, indent=2) + "\n", encoding="utf-8")
    return config_path


class _SpyConnection:
    """One shim->daemon socket: records bytes but forwards everything for real."""

    def __init__(self, conn, wire):
        self._conn = conn
        self._wire = wire

    def sendall(self, data):
        self._wire.append(("send", bytes(data)))
        return self._conn.sendall(data)

    def recv(self, n):
        data = self._conn.recv(n)
        self._wire.append(("recv", bytes(data)))
        return data

    def __enter__(self):
        self._conn.__enter__()
        return self

    def __exit__(self, *exc):
        return self._conn.__exit__(*exc)

    def __getattr__(self, name):
        return getattr(self._conn, name)


class WireSpy:
    """`socket` module facade recording the shim's IPC traffic to jellykodi-rs.

    Observability only: HELLO <pid> and PRIME_WIDGETS have no recorder-visible
    effect, so their wire bytes are the only place the tests can see them.
    Every byte is still written to / read from the real Unix socket."""

    def __init__(self, real_socket_module, wire):
        self._real = real_socket_module
        self._wire = wire
        self.AF_UNIX = real_socket_module.AF_UNIX
        self.SOCK_STREAM = real_socket_module.SOCK_STREAM

    def socket(self, *args, **kwargs):
        return _SpyConnection(self._real.socket(*args, **kwargs), self._wire)


class ServiceRunner:
    """Run the real service.py `run_service()` against a temp Kodi home.

    Installs the stubs, loads service.py fresh, and starts run_service() on a
    daemon thread.  The REAL subprocess.Popen inside run_service spawns
    jellykodi-rs, so the daemon spawn / adopt / restart paths run for real.
    `.player` and `.monitor` are the exact instances run_service() uses
    (injected before the thread starts) so tests can drive the playback and
    notification callbacks directly; `.wire` holds the shim's IPC traffic.
    """

    def __init__(self, kodi_home, recorder):
        self.kodi_home = kodi_home
        self.recorder = recorder
        self.module = None
        self.player = None
        self.monitor = None
        self.thread = None
        self.wire = []
        self._files = []
        # service.py's one-shot ReloadSkin flag is keyed on os.getppid(), which
        # is STABLE within one pytest process: without the setup/teardown reset
        # below, "ReloadSkin recorded exactly once" assertions become
        # order-dependent across tests.
        self._skin_flag = f"/tmp/jellykodi-skin-{os.getppid()}"

    @property
    def socket_path(self) -> str:
        return str(self.kodi_home.profile / "jellykodi.sock")

    @property
    def daemon_binary(self) -> str:
        return str(self.kodi_home.addon_dir / "bin" / "jellykodi-rs")

    def start(self) -> "ServiceRunner":
        self._remove_skin_flag()
        self.module = load_addon_module(
            "service", self.kodi_home.addon_dir, ["service.py"], self.recorder
        )
        self.module.socket = WireSpy(socket, self.wire)
        # service.py reassigns its daemon.log handle on every daemon respawn
        # and closes only the last one (service.py:661/673): the intermediate
        # handles would otherwise be finalized unclosed — ResourceWarning noise
        # under -W error::ResourceWarning.  Track every file the service module
        # opens and close them all in stop(): keeping the references alive
        # keeps CPython's finalizer (and its warning) out of the test run.
        self.module.open = self._tracked_open
        self.player = self.module.UnifiedJellyPlayer()
        self.monitor = self.module.UpNextMonitor()
        self.module.UnifiedJellyPlayer = lambda: self.player
        self.module.UpNextMonitor = lambda: self.monitor
        self.thread = threading.Thread(
            target=self.module.run_service, name="jellykodi-service", daemon=True
        )
        self.thread.start()
        return self

    def _tracked_open(self, *args, **kwargs):
        fh = open(*args, **kwargs)
        self._files.append(fh)
        return fh

    def wait_ready(self, timeout: float = 30.0) -> dict:
        """Poll STATUS until the daemon spawned by run_service answers."""
        from .ipc import ipc_send

        deadline = time.monotonic() + timeout
        last = None
        while time.monotonic() < deadline:
            try:
                status = ipc_send(self.socket_path, "STATUS", timeout=5.0)
            except (OSError, ValueError) as exc:
                last = exc
                time.sleep(0.05)
                continue
            if isinstance(status, dict) and status.get("online"):
                return status
            last = status
            time.sleep(0.05)
        raise RuntimeError(
            f"service daemon not ready within {timeout:.0f}s (last={last!r})"
        )

    def stop(self) -> None:
        if self.monitor is not None:
            self.monitor.abort_event.set()
        if self.thread is not None:
            self.thread.join(timeout=15)
            self.thread = None
        for fh in self._files:
            try:
                fh.close()
            except Exception:
                pass
        self._files.clear()
        self._remove_skin_flag()
        self._sweep_daemons()

    def _remove_skin_flag(self) -> None:
        try:
            os.remove(self._skin_flag)
        except OSError:
            pass

    def _sweep_daemons(self) -> None:
        """Safety net: run_service stops daemons it spawned (adopted daemons
        outlive it by design), so anything left on this test's own addon binary
        is a leak — SIGTERM it, then SIGKILL the stragglers."""
        try:
            out = subprocess.run(
                ["pgrep", "-f", self.daemon_binary],
                capture_output=True, text=True, timeout=10,
            ).stdout
        except (OSError, subprocess.SubprocessError):
            return
        pids = [int(p) for p in out.split() if p.strip().isdigit()]
        for pid in pids:
            try:
                os.kill(pid, 15)
            except OSError:
                pass
        if pids:
            time.sleep(0.3)
            for pid in pids:
                try:
                    os.kill(pid, 9)
                except OSError:
                    pass
