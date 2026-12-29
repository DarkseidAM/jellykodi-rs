"""Task 10 — service lifecycle (task-10-brief.md).

One test function per brief step (Steps 6-9), driving the REAL service.py
``run_service()`` through ServiceRunner against the fake Jellyfin.

* Step 6 asserts the startup handshake: ``HELLO <pid>`` and ``PRIME_WIDGETS``
  on the IPC wire (their only observable — the daemon exposes neither through
  STATUS and the shim logs neither), the one-shot ``ReloadSkin()`` keyed on
  ``/tmp/jellykodi-skin-<ppid>``, and the ``Container.Refresh`` issued when
  ``library_gen`` advances.
* Step 7 asserts adopt-vs-spawn with real ``pgrep`` process counts.
* Step 8 asserts the ``.restart_daemon`` flag consumes and restarts the
  daemon with a NEW pid.
* Step 9 asserts the ``apply_settings`` round trip (config rewrite + restart
  flag) through the real default.py.

All waits are polls with deadlines; the shared session fake is restored via
``POST /__admin/reset`` + ``/__admin/faults/clear`` in fixture teardown.
"""

from __future__ import annotations

import json
import os
import signal
import sqlite3
import subprocess
import time
import urllib.request

import pytest

from e2e.harness.addon import ServiceRunner, seed_service_config
from e2e.harness.ipc import ipc_send
from e2e.harness.kodi_db import scalar
from e2e.harness.sidecar import ensure_binary

# service.py's one-shot ReloadSkin flag: keyed on os.getpid(), which is
# STABLE within one pytest process — ServiceRunner resets it in setup AND
# teardown, and the tests assert its one-shot semantics.
SKIN_FLAG = f"/tmp/jellykodi-skin-{os.getpid()}"


# ------------------------------------------------------------ fake control plane


class FakeAdmin:
    """Thin client for the fake Jellyfin /__admin control plane (Task 10)."""

    def __init__(self, base_url: str):
        self.base_url = base_url.rstrip("/")

    def _post(self, path: str, payload: dict) -> dict:
        req = urllib.request.Request(
            self.base_url + path,
            data=json.dumps(payload).encode("utf-8"),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=10) as resp:
            return json.loads(resp.read())

    def reset(self):
        return self._post("/__admin/reset", {})

    def clear_faults(self):
        return self._post("/__admin/faults/clear", {})

    def mutate(self, op: str, **fields):
        return self._post("/__admin/mutate", {"op": op, **fields})


@pytest.fixture(autouse=True)
def _pristine_fake(fake_jellyfin):
    """Reset the shared session fake around every test in this module."""
    admin = FakeAdmin(fake_jellyfin.base_url)
    admin.reset()
    try:
        yield
    finally:
        admin.clear_faults()
        admin.reset()


@pytest.fixture()
def fake_admin(fake_jellyfin):
    return FakeAdmin(fake_jellyfin.base_url)


# ------------------------------------------------------------------- helpers


def _poll(check, *, timeout=30.0, interval=0.1, what="condition"):
    """Poll ``check`` until it returns a truthy value; fail on deadline."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(interval)
    raise AssertionError(f"timed out after {timeout:.1f}s waiting for {what}")


def _start_service(repo_root, kodi_home, recorder, fake_jellyfin) -> ServiceRunner:
    """Install the addon + seed profile/config.json, then run service.py."""
    kodi_home.install_addon(repo_root, ensure_binary(repo_root))
    seed_service_config(kodi_home, fake_jellyfin.base_url)
    return ServiceRunner(kodi_home, recorder).start()


@pytest.fixture()
def service_runner(repo_root, kodi_home, recorder, fake_jellyfin):
    runner = _start_service(repo_root, kodi_home, recorder, fake_jellyfin)
    try:
        runner.wait_ready()
        yield runner
    finally:
        runner.stop()


def _ipc_exchanges(wire):
    """Pair each IPC command the shim sent with the reply bytes that followed."""
    exchanges = []
    for direction, data in wire:
        if direction == "send":
            exchanges.append([data, b""])
        elif exchanges:
            exchanges[-1][1] += data
    return [(cmd, reply) for cmd, reply in exchanges]


def _reply_is_ok(reply: bytes) -> bool:
    try:
        return json.loads(reply.decode("utf-8").strip() or b"null") == {"ok": True}
    except (UnicodeDecodeError, json.JSONDecodeError):
        return False


def _daemon_pids() -> list:
    # -x (exact process name), not -f: the checkout path /home/.../jellykodi-rs
    # is itself a "jellykodi-rs" substring, so a -f match also counts test
    # runners and shells whose cmdline embeds the repo path.
    out = subprocess.run(
        ["pgrep", "-x", "jellykodi-rs"], capture_output=True, text=True, timeout=10
    ).stdout
    return sorted(int(p) for p in out.split() if p.strip().isdigit())


def _status(socket_path: str) -> dict:
    try:
        return ipc_send(socket_path, "STATUS", timeout=5.0)
    except (OSError, ValueError):
        return {}


# ------------------------------------------- Step 6: startup, prime, ReloadSkin


def test_service_startup_hello_prime_reloadskin_and_library_gen_refresh(
    repo_root, kodi_home, recorder, fake_jellyfin, fake_admin
):
    runner = _start_service(repo_root, kodi_home, recorder, fake_jellyfin)
    try:
        # HELLO <pid> sent — register_kodi_pid's only observable is its wire
        # bytes (the daemon exposes no registered pid and the shim logs none).
        _poll(
            lambda: any(
                cmd == f"HELLO {os.getpid()}\n".encode()
                for cmd, _ in _ipc_exchanges(runner.wire)
            ),
            what="HELLO <pid> on the IPC wire",
        )

        # PRIME_WIDGETS ok — sent and acknowledged before widgets latched.
        _poll(
            lambda: any(
                cmd == b"PRIME_WIDGETS\n" and _reply_is_ok(reply)
                for cmd, reply in _ipc_exchanges(runner.wire)
            ),
            what="PRIME_WIDGETS acknowledged ok",
        )

        # ReloadSkin() recorded exactly once, guarded by the one-shot flag.
        _poll(lambda: recorder.builtin_calls("ReloadSkin()"), what="ReloadSkin after prime")
        assert recorder.builtin_calls("ReloadSkin()") == ["ReloadSkin()"]
        assert os.path.exists(SKIN_FLAG), "the one-shot skin flag must exist before ReloadSkin"

        # Container.Refresh when library_gen changes: wait for the service's
        # own startup refresh baseline, then apply a delta that bumps the gen.
        _poll(
            lambda: [m for _, m in recorder.logs if "new daemon; refreshed containers" in m],
            what="service status-poll baseline",
        )
        logs_seen = len(recorder.logs)
        builtins_seen = len(recorder.builtins)
        # Window.IsMedia is false on the harness home screen by default; open
        # the media window (with home hidden) so the gen-change notification
        # only issues the refresh through the media-window branch.
        recorder.cond_values["Window.IsMedia"] = True
        recorder.cond_values["Window.IsVisible(home)"] = False
        fake_admin.mutate("set_played", id="jf-movie-1080", played=True)
        fake_jellyfin.push_ws({"MessageType": "UserDataChanged"})
        _poll(
            lambda: [m for _, m in recorder.logs[logs_seen:] if "delta sync applied" in m],
            what="library_gen change notification",
        )
        new_builtins = recorder.builtins[builtins_seen:]
        assert "UpdateLibrary(video)" in new_builtins, new_builtins
        assert "Container.Refresh" in new_builtins, new_builtins

        # Still exactly one ReloadSkin across the whole run.
        assert recorder.builtin_calls("ReloadSkin()") == ["ReloadSkin()"]
    finally:
        runner.stop()


# --------------------------------------------- Step 7: daemon adopt vs spawn


def test_daemon_adopted_then_restarted_when_it_dies(
    repo_root, kodi_home, recorder, fake_jellyfin, sidecar
):
    sidecar.wait_ready()
    before = _daemon_pids()
    assert len(before) == 1, before  # exactly the harness sidecar daemon

    runner = _start_service(repo_root, kodi_home, recorder, fake_jellyfin)
    try:
        runner.wait_ready()
        # Adopt: the log records it, and no second jellykodi-rs process spawns.
        _poll(
            lambda: [m for _, m in recorder.logs if "adopting already-running daemon" in m],
            what="adopt log line",
        )
        assert _daemon_pids() == before, "adopt must not spawn a second daemon"
        assert not [m for _, m in recorder.logs if "started daemon pid=" in m]

        # Kill the adopted daemon: run_service must notice and spawn a new one.
        sidecar.stop()
        _poll(
            lambda: (lambda p: p if p and p[0] != before[0] else None)(_daemon_pids()),
            what="replacement daemon spawned after the adopted one died",
        )
        _poll(
            lambda: [m for _, m in recorder.logs if "restarted missing daemon pid=" in m],
            what="restart log line",
        )
        assert len(_daemon_pids()) == 1, _daemon_pids()
    finally:
        runner.stop()


# --------------------------------------- Step 7b: slow swap replacement ordering


def test_adopted_daemon_replacement_waits_for_slow_swap(
    repo_root, kodi_home, recorder, fake_jellyfin, sidecar
):
    sidecar.wait_ready()
    _poll(
        lambda: (
            lambda st: st
            if st and not st.get("syncing") and st.get("last_full_sync")
            else None
        )(_status(sidecar.socket_path)),
        timeout=60.0,
        what="initial full sync completion",
    )
    old_pid = _poll(lambda: _status(sidecar.socket_path).get("pid"), what="initial daemon pid")

    runner = _start_service(repo_root, kodi_home, recorder, fake_jellyfin)
    db = kodi_home.database / "MyVideos150.db"
    bak = db.with_name(db.name + ".jellykodi.bak")
    lock = sqlite3.connect(str(db), isolation_level=None)
    try:
        _poll(
            lambda: [m for _, m in recorder.logs if "adopting already-running daemon" in m],
            what="adopt log line",
        )
        lock.execute("BEGIN IMMEDIATE")
        try:
            bak.unlink(missing_ok=True)
            sidecar.send("RESYNC")
            _poll(lambda: bak.exists(), timeout=30.0, what="swap start (recovery backup written)")

            os.kill(old_pid, signal.SIGTERM)
            deadline = time.monotonic() + 4.0
            while time.monotonic() < deadline:
                assert _daemon_pids() == [old_pid], (
                    "replacement daemon must wait for the old process to exit; "
                    f"pids={_daemon_pids()}"
                )
                time.sleep(0.1)
            assert _status(sidecar.socket_path).get("pid") == old_pid, (
                "STATUS must stay responsive while the blocking swap finishes"
            )
        finally:
            try:
                lock.execute("ROLLBACK")
            finally:
                lock.close()

        new_status = _poll(
            lambda: (
                lambda st: st if st.get("pid") not in (None, old_pid) else None
            )(_status(sidecar.socket_path)),
            timeout=60.0,
            what="replacement daemon answering STATUS",
        )

        def _single_replacement():
            if sidecar.is_running():
                return False
            return _daemon_pids() == [new_status["pid"]]

        _poll(
            _single_replacement,
            timeout=30.0,
            what="single replacement daemon",
        )
        assert scalar(str(db), "SELECT COUNT(*) FROM movie") >= 1
        assert not any(kodi_home.temp.glob("*_jellykodi_staging*.db"))
    finally:
        lock.close()
        runner.stop()


# ---------------------------------------------- Step 8: .restart_daemon flag


def test_restart_daemon_flag_is_consumed_and_restarts_with_new_pid(
    kodi_home, service_runner
):
    runner = service_runner
    sock = runner.socket_path
    old_pid = _poll(lambda: _status(sock).get("pid"), what="daemon pid before restart")

    flag = kodi_home.profile / ".restart_daemon"
    flag.write_text("", encoding="utf-8")

    # The flag is consumed (file gone) and the daemon restarts with a NEW pid.
    _poll(lambda: not flag.exists(), what=".restart_daemon consumed")
    new_status = _poll(
        lambda: (lambda st: st if st.get("pid") not in (None, old_pid) else None)(_status(sock)),
        what="restarted daemon answering STATUS with a new pid",
    )
    assert new_status["pid"] != old_pid
    assert [m for _, m in runner.recorder.logs if "restarting daemon after settings apply" in m]
    assert not flag.exists()


# --------------------------------------------- Step 9: apply_settings round trip


def test_apply_settings_rewrites_config_and_creates_restart_flag(
    kodi_home, recorder, run_plugin
):
    # Seed an existing service config first: apply_settings rewrites it.
    seed_service_config(kodi_home, "https://jf-old.invalid")
    token_cache = kodi_home.profile / "token_cache.json"
    token_cache.write_text('{"token":"stale-cached"}', encoding="utf-8")
    # The new server values are Kodi settings — _apply_server_settings reads
    # addon settings (not query params) when mode=apply_settings runs.
    recorder.settings.update({
        "server_url": "https://jf-new.invalid/",
        "user_id": "jf-user-new",
        "username": "jf-alice",
        "app_password": "jf-app-password",
        "access_token": "jf-token-new",
        "device_id": "jf-device-new",
    })

    run_plugin({"mode": "apply_settings"})

    cfg_path = kodi_home.profile / "config.json"
    cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
    assert os.stat(cfg_path).st_mode & 0o777 == 0o600
    assert cfg["server_url"] == "https://jf-new.invalid"
    assert cfg["user_id"] == "jf-user-new"
    assert cfg["username"] == "jf-alice"
    assert cfg["app_password"] == "jf-app-password"
    assert cfg["access_token"] == "jf-token-new"
    assert cfg["device_id"] == "jf-device-new"
    assert not token_cache.exists()
    # Rewritten in place: the service's path layout survives untouched.
    assert cfg["socket_path"] == str(kodi_home.profile / "jellykodi.sock")
    assert (kodi_home.profile / ".restart_daemon").exists()


def test_apply_settings_bootstraps_complete_0600_config_without_existing_file(
    kodi_home, recorder, run_plugin
):
    cfg_path = kodi_home.profile / "config.json"
    if cfg_path.exists():
        cfg_path.unlink()
    recorder.settings.update({
        "server_url": "https://jf-boot.invalid/",
        "user_id": "jf-user-boot",
        "username": "jf-alice",
        "app_password": "jf-app-password",
        "access_token": "jf-token-boot",
        "device_id": "jf-device-boot",
    })

    run_plugin({"mode": "apply_settings"})

    assert cfg_path.exists()
    assert os.stat(cfg_path).st_mode & 0o777 == 0o600
    cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
    required_keys = (
        "server_url",
        "user_id",
        "username",
        "app_password",
        "access_token",
        "device_id",
        "device_name",
        "socket_path",
        "kodi_db_dir",
        "staging_dir",
        "map_db_path",
        "playback_timeout_secs",
        "http_timeout_secs",
        "sync_page_size",
        "sync_concurrency",
        "sync_concurrency_playing",
        "cast_limit",
        "kodisync_poll_secs",
    )
    for key in required_keys:
        assert key in cfg, f"missing required config key: {key}"
    assert cfg["server_url"] == "https://jf-boot.invalid"
    assert cfg["socket_path"] == str(kodi_home.profile / "jellykodi.sock")


def test_daemon_log_rotates_when_exceeding_cap(repo_root, kodi_home, recorder, tmp_path):
    from e2e.harness.addon import load_addon_module

    kodi_home.install_addon(repo_root, ensure_binary(repo_root))
    svc = load_addon_module("service", kodi_home.addon_dir, ["service.py"], recorder)
    log_path = tmp_path / "daemon.log"
    payload = b"x" * (2 * 1024 * 1024 + 128)
    log_path.write_bytes(payload)

    fh = svc._open_daemon_log(str(log_path))
    try:
        rotated = tmp_path / "daemon.log.1"
        assert rotated.exists(), "daemon.log.1 should exist after rotation"
        assert rotated.read_bytes() == payload
        assert log_path.stat().st_size == 0
    finally:
        fh.close()


def test_daemon_log_writer_rotates_without_losing_appends(
    repo_root, kodi_home, recorder, tmp_path
):
    from e2e.harness.addon import load_addon_module

    kodi_home.install_addon(repo_root, ensure_binary(repo_root))
    svc = load_addon_module("service", kodi_home.addon_dir, ["service.py"], recorder)
    log_path = tmp_path / "daemon.log"
    first = b"a" * 700
    second = b"b" * 700
    third = b"c" * 100
    writer = svc._RotatingDaemonLog(str(log_path), max_bytes=1024)
    try:
        writer.write(first)
        writer.write(second)
        writer.write(third)
    finally:
        writer.close()
    rotated = tmp_path / "daemon.log.1"
    assert rotated.exists()
    assert rotated.read_bytes() + log_path.read_bytes() == first + second + third


def test_cleanup_stale_skin_flags_ignores_overflow_pids(repo_root, kodi_home, recorder):
    from e2e.harness.addon import load_addon_module

    kodi_home.install_addon(repo_root, ensure_binary(repo_root))
    svc = load_addon_module("service", kodi_home.addon_dir, ["service.py"], recorder)
    bad_flag = "/tmp/jellykodi-skin-999999999999"
    with open(bad_flag, "w", encoding="utf-8"):
        pass
    try:
        svc._cleanup_stale_skin_flags()
    finally:
        try:
            os.remove(bad_flag)
        except OSError:
            pass

