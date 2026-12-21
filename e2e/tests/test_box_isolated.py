"""Unit tests for the isolated box tier helpers (no CoreELEC box required)."""

from __future__ import annotations

import fcntl
import os
import pathlib
import struct
import subprocess
import sys
import time
from types import SimpleNamespace

import pytest

from e2e.box import isolated


def _elf_header(e_machine: int, elf_class: int = 2) -> bytes:
    hdr = bytearray(20)
    hdr[:4] = b"\x7fELF"
    hdr[4] = elf_class
    hdr[5] = 1
    struct.pack_into("<H", hdr, 18, e_machine)
    return bytes(hdr)


def test_elf_is_aarch64_checks_class_and_machine(tmp_path):
    good = tmp_path / "aarch64"
    good.write_bytes(_elf_header(183))
    assert isolated.elf_is_aarch64(good)

    wrong_machine = tmp_path / "x86_64"
    wrong_machine.write_bytes(_elf_header(62))
    assert not isolated.elf_is_aarch64(wrong_machine)

    wrong_class = tmp_path / "elf32"
    wrong_class.write_bytes(_elf_header(183, elf_class=1))
    assert not isolated.elf_is_aarch64(wrong_class)

    garbage = tmp_path / "garbage"
    garbage.write_bytes(b"not an elf")
    assert not isolated.elf_is_aarch64(garbage)


def test_validate_remote_temp_only_accepts_mktemp_paths():
    valid = "/tmp/jellykodi-e2e-AbC123"
    assert isolated.validate_remote_temp(valid) == valid
    for bad in (
        "",
        "/storage/.kodi/addons/plugin.video.jellykodi",
        "/storage/.kodi/temp/jellykodi-e2e-AbC123",
        "/tmp/jellykodi-e2e-../escape",
        "/tmp/jellykodi-e2e-abc\n",
        "/tmp/somethingelse",
        "/storage/jellykodi-e2e-abc",
    ):
        with pytest.raises(RuntimeError):
            isolated.validate_remote_temp(bad)


def test_unit_name_for_temp_and_sandbox_command():
    remote_temp = "/tmp/jellykodi-e2e-AbC123"
    unit = isolated.unit_name_for_temp(remote_temp)
    assert unit == "jellykodi-e2e-AbC123"
    cmd = isolated.systemd_run_command(unit, remote_temp)
    assert "--unit=jellykodi-e2e-AbC123" in cmd
    assert "--collect" in cmd
    assert "--quiet" in cmd
    assert "User=65534" in cmd and "Group=65534" in cmd
    assert "NoNewPrivileges=yes" in cmd
    assert "ProtectSystem=strict" in cmd
    assert "ProtectHome=yes" in cmd
    assert "PrivateTmp=yes" in cmd
    assert "InaccessiblePaths=/storage/.kodi /storage/backup" in cmd
    assert f"BindPaths={remote_temp}/run:/tmp/run" in cmd
    assert "After=jellykodi-e2e-AbC123-bridge.service" in cmd
    assert "BindsTo=jellykodi-e2e-AbC123-bridge.service" in cmd
    assert "Requisite=jellykodi-e2e-AbC123-bridge.service" in cmd
    assert "ReadWritePaths=/tmp" not in cmd
    assert "RuntimeMaxSec=300" in cmd
    assert f"ExecStopPost=+/bin/rm -rf {remote_temp}/run" in cmd
    assert "--setenv=NO_COLOR=1" in cmd
    assert "python3 -c" not in cmd
    assert "jellykodi-rs --config config.json" in cmd

    bridge = isolated.bridge_run_command(unit, remote_temp)
    assert "--unit=jellykodi-e2e-AbC123-bridge" in bridge
    assert f"User={isolated.BRIDGE_USER}" in bridge
    assert f"Group={isolated.BRIDGE_GROUP}" in bridge
    assert "User=65534" not in bridge
    assert "ProtectSystem=strict" in bridge and "ProtectHome=yes" in bridge
    assert "PrivateTmp=yes" in bridge
    assert "InaccessiblePaths=/storage/.kodi /storage/backup" in bridge
    assert f"BindPaths={remote_temp}/bridge:/tmp/bridge {remote_temp}/run:/tmp/run" in bridge
    assert "python3 -c" in bridge and "/tmp/bridge/bridge.sock" in bridge
    assert "/tmp/run/jellykodi.sock" in bridge
    assert isolated.GLOBAL_LOCK in bridge
    assert f"ReadWritePaths={isolated.GLOBAL_LOCK}" in bridge
    assert "fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)" in isolated.BRIDGE_PY
    assert f"ExecStopPost=+/bin/rm -rf {remote_temp}/bridge" in bridge
    assert "RuntimeMaxSec=300" in bridge


def test_stale_reclaim_command_checks_lock_both_units_and_recognized_state():
    cmd = isolated.stale_reclaim_command()
    assert "flock -n \"$d\"" in cmd
    assert "ActiveState" in cmd and "LoadState" in cmd
    assert "$unit\" \"$unit-bridge\"" in cmd
    assert "active|activating|deactivating|reloading" in cmd
    assert "inactive|failed|maintenance" in cmd
    assert "not-found|dead|masked|stale" in cmd
    assert "loaded) exit" in cmd
    assert "exit 10" in cmd
    assert "age" in cmd and "900" in cmd and "rm -rf" in cmd
    assert "systemctl is-active" not in cmd


def test_locked_temp_command_allocates_and_holds_flock():
    cmd = isolated.locked_temp_command()
    assert isolated.GLOBAL_LOCK.startswith("/run/")
    assert "/tmp/" not in isolated.GLOBAL_LOCK
    assert isolated.GLOBAL_LOCK in cmd
    assert "exec 9>>" in cmd and "flock -n 9" in cmd and "echo BUSY" in cmd
    assert f"chown root:{isolated.BRIDGE_GROUP}" in cmd
    assert "chmod 0660" in cmd
    assert "ActiveState" in cmd and "LoadState" in cmd
    assert "$unit\" \"$unit-bridge\"" in cmd
    assert "active|activating|deactivating|reloading" in cmd
    assert "mktemp -d /tmp/jellykodi-e2e-XXXXXX" in cmd
    assert "printf '%s\\n' \"$d\"" in cmd
    assert "exec flock -x \"$d\"" in cmd
    assert "echo locked" in cmd
    assert "HUP TERM INT PIPE" in cmd


def test_bridge_atomically_acquires_global_lock(tmp_path):
    lock = tmp_path / "global.lock"
    lock.write_text("", encoding="utf-8")
    listen = tmp_path / "bridge.sock"
    proc = subprocess.Popen(
        [sys.executable, "-c", isolated.BRIDGE_PY, str(listen),
         str(tmp_path / "target.sock"), str(lock)]
    )
    try:
        deadline = time.monotonic() + 5
        while not listen.exists():
            assert proc.poll() is None, f"bridge exited early: {proc.returncode}"
            assert time.monotonic() < deadline, "bridge did not bind listener"
            time.sleep(0.02)
        fd = os.open(lock, os.O_RDWR)
        try:
            with pytest.raises(BlockingIOError):
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        finally:
            os.close(fd)
    finally:
        proc.terminate()
        proc.wait(timeout=5)

    fd = os.open(lock, os.O_RDWR)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        proc2 = subprocess.Popen(
            [sys.executable, "-c", isolated.BRIDGE_PY, str(tmp_path / "b2.sock"),
             str(tmp_path / "t2.sock"), str(lock)]
        )
        assert proc2.wait(timeout=10) != 0
        assert not (tmp_path / "b2.sock").exists()
    finally:
        os.close(fd)


def _spawn_local_lock_holder(path: pathlib.Path) -> subprocess.Popen:
    code = (
        "import fcntl, os, sys\n"
        "fd = os.open(sys.argv[1], os.O_RDWR)\n"
        "fcntl.flock(fd, fcntl.LOCK_EX)\n"
        "print('locked', flush=True)\n"
        "sys.stdin.read()\n"
    )
    proc = subprocess.Popen(
        [sys.executable, "-c", code, str(path)],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
    )
    assert proc.stdout.readline().strip() == "locked"
    return proc


def test_holder_disconnect_second_admission_blocks_old_bridge_launch(tmp_path):
    lock = tmp_path / "global.lock"
    lock.write_text("", encoding="utf-8")
    listen = tmp_path / "bridge.sock"

    # First run's setup holder owns the global lock, then disconnects.
    holder = _spawn_local_lock_holder(lock)
    isolated.release_lock_holder(holder)
    assert holder.poll() is not None

    # Second admission wins the released global lock.
    second = _spawn_local_lock_holder(lock)
    try:
        # First run now tries to launch its bridge; it must not bind.
        bridge = subprocess.Popen(
            [sys.executable, "-c", isolated.BRIDGE_PY, str(listen),
             str(tmp_path / "target.sock"), str(lock)]
        )
        assert bridge.wait(timeout=10) != 0
        assert not listen.exists()
    finally:
        isolated.release_lock_holder(second)

    # Once the second run releases the lock, a bridge can launch normally.
    ok_listen = tmp_path / "bridge-ok.sock"
    bridge_ok = subprocess.Popen(
        [sys.executable, "-c", isolated.BRIDGE_PY, str(ok_listen),
         str(tmp_path / "target.sock"), str(lock)]
    )
    try:
        deadline = time.monotonic() + 5
        while not ok_listen.exists():
            assert bridge_ok.poll() is None
            assert time.monotonic() < deadline
            time.sleep(0.02)
    finally:
        bridge_ok.terminate()
        bridge_ok.wait(timeout=5)


def test_validate_snapshot_requires_numeric_db_stat_evidence():
    good_sha = "a" * 64
    base = {
        "kodi_active": "active",
        "kodi_pid": "101032",
        "addon_sha": good_sha,
        "live_files": ["/storage/.kodi/userdata/Database/MyVideos150.db:1700000000:4096"],
    }
    assert isolated.validate_snapshot(dict(base)) is not None
    mixed = dict(base, live_files=[
        "/storage/.kodi/userdata/Database/MyVideos150.db:1700000000:4096",
        "/storage/.kodi/userdata/addon_data/plugin.video.jellykodi/jellykodi_map.db:?:?",
    ])
    assert isolated.validate_snapshot(mixed) is not None
    with pytest.raises(RuntimeError):
        isolated.validate_snapshot(dict(base, live_files=[
            "/storage/.kodi/userdata/Database/MyVideos150.db:?:?",
            "/storage/.kodi/userdata/addon_data/plugin.video.jellykodi/jellykodi_map.db:?:?",
        ]))


def test_sandbox_sqlite_snapshot_command_is_confined_and_consistent():
    remote_temp = "/tmp/jellykodi-e2e-AbC123"
    cmd = isolated.sandbox_sqlite_snapshot_command(remote_temp, "jellykodi-e2e-AbC123")
    assert "--wait" in cmd and "--pipe" in cmd and "--quiet" in cmd
    assert "User=65534" in cmd and "Group=65534" in cmd
    assert "NoNewPrivileges=yes" in cmd
    assert "ProtectSystem=strict" in cmd and "ProtectHome=yes" in cmd
    assert "PrivateTmp=yes" in cmd
    assert "InaccessiblePaths=/storage/.kodi /storage/backup" in cmd
    assert f"BindPaths={remote_temp}/run:/tmp/run" in cmd
    assert "/usr/bin/python3" in cmd
    assert "mode=ro" in isolated.SNAPSHOT_PY
    assert "src.backup(dst)" in isolated.SNAPSHOT_PY
    assert "base64.b64encode" in isolated.SNAPSHOT_PY


def test_ensure_lock_holder_aborts_when_holder_exits():
    isolated.ensure_lock_holder(SimpleNamespace(poll=lambda: None))
    with pytest.raises(RuntimeError):
        isolated.ensure_lock_holder(None)
    with pytest.raises(RuntimeError):
        isolated.ensure_lock_holder(SimpleNamespace(poll=lambda: 1))


def test_require_root_ssh_rejects_non_root_users():
    isolated.require_root_ssh("0\n")
    for bad in ("1", "1000\n", "", "root"):
        with pytest.raises(RuntimeError, match="root SSH user"):
            isolated.require_root_ssh(bad)


def test_cleanup_units_attempts_bridge_even_if_main_stop_errors():
    class _Box:
        def __init__(self):
            self.calls = []

        def run(self, command, **kwargs):
            self.calls.append(command)
            if "systemctl stop jellykodi-e2e-AbC123 " in command:
                raise RuntimeError("ssh lost")
            if "systemctl stop" in command:
                return ""
            return "state=inactive\nload=not-found"

    box = _Box()
    results = isolated.cleanup_units(
        box, "jellykodi-e2e-AbC123", "jellykodi-e2e-AbC123-bridge"
    )
    assert results["main"][0] is False and "ssh lost" in results["main"][1]
    assert results["bridge"] == (True, "inactive/not-found")
    assert any("jellykodi-e2e-AbC123-bridge" in c for c in box.calls)
    assert isolated.cleanup_units(box, "", "") == {
        "main": (True, "no unit"),
        "bridge": (True, "no unit"),
    }


def test_sandbox_read_command_confines_reads_and_validates_paths():
    remote_temp = "/tmp/jellykodi-e2e-AbC123"
    cmd = isolated.sandbox_read_command(remote_temp, "jellykodi-e2e-AbC123", "daemon.log")
    assert "--wait" in cmd and "--pipe" in cmd and "--quiet" in cmd
    assert "User=65534" in cmd and "Group=65534" in cmd
    assert "NoNewPrivileges=yes" in cmd
    assert "ProtectSystem=strict" in cmd and "ProtectHome=yes" in cmd
    assert "PrivateTmp=yes" in cmd
    assert f"BindPaths={remote_temp}/run:/tmp/run" in cmd
    assert "InaccessiblePaths=/storage/.kodi /storage/backup" in cmd
    assert "/bin/cat /tmp/run/daemon.log" in cmd
    for bad in ("/etc/passwd", "../daemon.log", "Database/../x", "a b", ""):
        with pytest.raises(RuntimeError):
            isolated.sandbox_read_command(remote_temp, "unit", bad)


def test_bridge_clears_connect_timeout_for_slow_ipc_responses():
    assert "unix.settimeout(10)" in isolated.BRIDGE_PY
    assert "unix.settimeout(None)" in isolated.BRIDGE_PY
    assert "AF_UNIX" in isolated.BRIDGE_PY
    assert "chmod(listen_path, 0o600)" in isolated.BRIDGE_PY


def test_build_config_keeps_every_path_inside_service_temp():
    cfg = isolated.build_config(isolated.SERVICE_TEMP, "http://127.0.0.1:4567/")
    assert cfg["server_url"] == "http://127.0.0.1:4567"
    for field in ("socket_path", "kodi_db_dir", "staging_dir", "map_db_path"):
        assert cfg[field].startswith(isolated.SERVICE_TEMP + "/"), (field, cfg[field])
    isolated.assert_isolated_config(cfg, isolated.SERVICE_TEMP)


def test_assert_isolated_config_rejects_live_paths_and_real_server():
    service_temp = isolated.SERVICE_TEMP
    cfg = isolated.build_config(service_temp, "http://127.0.0.1:4567")

    escaped = dict(cfg, map_db_path="/storage/.kodi/userdata/plugin/jellykodi_map.db")
    with pytest.raises(RuntimeError):
        isolated.assert_isolated_config(escaped, service_temp)

    live_addon = dict(cfg, staging_dir="/storage/.kodi/addons/plugin.video.jellykodi/temp")
    with pytest.raises(RuntimeError):
        isolated.assert_isolated_config(live_addon, service_temp)

    real_server = dict(cfg, server_url="https://jellyfin.darkseid.in")
    with pytest.raises(RuntimeError):
        isolated.assert_isolated_config(real_server, service_temp)

    external = dict(cfg, socket_path="/tmp/jellykodi.sock")
    with pytest.raises(RuntimeError):
        isolated.assert_isolated_config(external, service_temp)


def test_expected_stream_url():
    assert isolated.expected_stream_url("http://127.0.0.1:4567/", "jf-movie-1080") == (
        "http://127.0.0.1:4567/Videos/jf-movie-1080/stream"
    )


def test_error_lines_ignores_ansi_colour_codes():
    log = "\n".join([
        "2026-12-20T12:00:00Z  INFO jellykodi_rs: started",
        "2026-12-20T12:00:01Z  WARN jellykodi_rs: retrying",
        "2026-12-20T12:00:02Z \x1b[31mERROR\x1b[0m jellykodi_rs: sync failed",
        "2026-12-20T12:00:03Z  ERROR jellykodi_rs: another failure",
    ])
    bad = isolated.error_lines(log)
    assert len(bad) == 2
    assert "sync failed" in bad[0]
    assert "another failure" in bad[1]
    assert isolated.error_lines("2026 INFO all good") == []


def test_parse_snapshot_reads_live_state_fields():
    good_sha = "a" * 64
    text = "\n".join([
        "kodi_active=active",
        "kodi_pid=1234",
        f"addon_sha={good_sha}",
        "live_file=/storage/.kodi/userdata/Database/MyVideos150.db:1700000000:4096",
        "live_file=/storage/.kodi/userdata/addon_data/plugin.video.jellykodi/jellykodi_map.db:1700000001:1024",
    ])
    snap = isolated.parse_snapshot(text)
    assert snap["kodi_active"] == "active"
    assert snap["kodi_pid"] == "1234"
    assert snap["addon_sha"] == good_sha
    assert snap["live_files"] == [
        "/storage/.kodi/userdata/Database/MyVideos150.db:1700000000:4096",
        "/storage/.kodi/userdata/addon_data/plugin.video.jellykodi/jellykodi_map.db:1700000001:1024",
    ]
    assert isolated.validate_snapshot(snap) is snap

    for missing in ("kodi_active", "kodi_pid", "addon_sha"):
        incomplete = dict(snap)
        incomplete.pop(missing)
        with pytest.raises(RuntimeError):
            isolated.validate_snapshot(incomplete)
    for bad_sha in ("", "?", "deadbeef", "12345:67890", "z" * 64):
        with pytest.raises(RuntimeError):
            isolated.validate_snapshot(dict(snap, addon_sha=bad_sha))
    with pytest.raises(RuntimeError):
        isolated.validate_snapshot(dict(snap, live_files=[]))
    with pytest.raises(RuntimeError):
        isolated.validate_snapshot(isolated.parse_snapshot(""))


def test_find_remote_free_port_validates_python_output():
    class _Box:
        def __init__(self, out):
            self.out = out
            self.calls = []

        def run(self, command, **kwargs):
            self.calls.append(command)
            return self.out

    box = _Box("43123")
    assert isolated.find_remote_free_port(box) == 43123
    assert "127.0.0.1" in box.calls[-1]

    with pytest.raises(RuntimeError):
        isolated.find_remote_free_port(_Box("not-a-port"))


def test_remote_box_ssh_and_scp_commands(monkeypatch, tmp_path):
    calls = []

    def fake_run(argv, **kwargs):
        calls.append(argv)
        return SimpleNamespace(returncode=0, stdout="ok\n", stderr="")

    monkeypatch.setattr(isolated.subprocess, "run", fake_run)
    box = isolated.RemoteBox("100.127.197.112", "root")
    assert box.run("echo ok") == "ok"
    assert calls[-1][0] == "ssh" and calls[-1][-2:] == ["root@100.127.197.112", "echo ok"]

    local = tmp_path / "file.bin"
    box.scp_to(local, "/tmp/jellykodi-e2e-abc/file")
    assert calls[-1][0] == "scp"
    assert calls[-1][-1] == "root@100.127.197.112:/tmp/jellykodi-e2e-abc/file"

    box.scp_from("/tmp/jellykodi-e2e-abc/db", local)
    assert calls[-1][0] == "scp"
    assert calls[-1][-2] == "root@100.127.197.112:/tmp/jellykodi-e2e-abc/db"


def test_stop_unit_fails_closed_on_ssh_or_state_errors():
    class _Box:
        def __init__(self, replies):
            self.replies = list(replies)
            self.calls = []

        def run(self, command, **kwargs):
            self.calls.append(command)
            reply = self.replies.pop(0)
            if isinstance(reply, Exception):
                raise reply
            return reply

    assert isolated._stop_unit(_Box(["", "state=inactive\nload=not-found"]),
                              "unit") == (True, "inactive/not-found")
    assert isolated._stop_unit(_Box(["", "state=inactive\nload=loaded"]),
                              "unit") == (True, "inactive/loaded")
    assert isolated._stop_unit(_Box(["", "state=failed\nload=loaded"]),
                              "unit") == (True, "failed/loaded")
    assert isolated._stop_unit(_Box(["", "state=active\nload=loaded"]),
                              "unit") == (False, "active/loaded")
    with pytest.raises(RuntimeError):
        isolated._stop_unit(_Box(["", "state=\nload="]), "unit")
    with pytest.raises(RuntimeError):
        isolated._stop_unit(_Box(["", "state=weird\nload=loaded"]), "unit")
    with pytest.raises(RuntimeError):
        isolated._stop_unit(_Box(["", "state=unknown\nload=loaded"]), "unit")
    with pytest.raises(RuntimeError):
        isolated._stop_unit(_Box([RuntimeError("ssh down")]), "unit")
    assert isolated._stop_unit(_Box([]), "") == (True, "no unit")


def test_sigterm_handler_is_suppressed_only_during_cleanup(monkeypatch):
    monkeypatch.setattr(isolated, "TERMINATED", False)
    monkeypatch.setattr(isolated, "IN_CLEANUP", False)
    with pytest.raises(isolated.Terminated):
        isolated._on_sigterm(15)
    assert isolated.TERMINATED is True

    monkeypatch.setattr(isolated, "TERMINATED", False)
    monkeypatch.setattr(isolated, "IN_CLEANUP", True)
    isolated._on_sigterm(15)  # must not interrupt cleanup
    assert isolated.TERMINATED is True

    import signal
    installed = {}
    monkeypatch.setattr(isolated.signal, "signal",
                        lambda sig, fn: installed.setdefault(sig, fn))
    isolated.install_signal_handlers()
    assert installed == {
        signal.SIGTERM: isolated._on_sigterm,
        signal.SIGINT: isolated._on_sigterm,
    }


def test_fake_jellyfin_box_mode_omits_admin_control_plane():
    import asyncio
    import urllib.error
    import urllib.request
    from e2e.fakejellyfin.app import start_fake
    from e2e.fixtures.library import build_library

    async def run():
        fake = await start_fake(build_library(), enable_admin=False)
        try:
            with pytest.raises(urllib.error.HTTPError) as exc:
                urllib.request.urlopen(fake.base_url + "/__admin/state", timeout=5)
            assert exc.value.code == 404
            with urllib.request.urlopen(
                fake.base_url + "/System/Info/Public", timeout=5
            ) as resp:
                assert resp.status == 200
        finally:
            await fake.close()

    asyncio.run(run())


def test_remote_box_run_raises_on_ssh_failure(monkeypatch):
    def fake_run(argv, **kwargs):
        return SimpleNamespace(returncode=255, stdout="", stderr="boom")

    monkeypatch.setattr(isolated.subprocess, "run", fake_run)
    box = isolated.RemoteBox("host", "root")
    with pytest.raises(RuntimeError, match="boom"):
        box.run("echo ok")
    assert box.run("echo ok", check=False) == ""


def test_isolated_script_has_no_live_playback_or_deploy_hooks():
    source = pathlib.Path(isolated.__file__).read_text(encoding="utf-8")
    for forbidden in (
        "E2E_BOX_FULL",
        "systemctl stop kodi",
        "systemctl start kodi",
        "killall",
        "deploy.sh",
        "rollback.sh",
    ):
        assert forbidden not in source, forbidden
