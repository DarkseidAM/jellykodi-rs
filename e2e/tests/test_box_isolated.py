"""Unit tests for the isolated box tier helpers (no CoreELEC box required)."""

from __future__ import annotations

import pathlib
import struct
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
    valid = "/storage/.kodi/temp/jellykodi-e2e-AbC123"
    assert isolated.validate_remote_temp(valid) == valid
    for bad in (
        "",
        "/storage/.kodi/addons/plugin.video.jellykodi",
        "/storage/.kodi/temp/jellykodi-e2e-../escape",
        "/storage/.kodi/temp/jellykodi-e2e-abc\n",
        "/storage/.kodi/temp/somethingelse",
        "/storage/backup/jellykodi-e2e-abc",
    ):
        with pytest.raises(RuntimeError):
            isolated.validate_remote_temp(bad)


def test_build_config_keeps_every_path_inside_remote_temp():
    remote_temp = "/storage/.kodi/temp/jellykodi-e2e-AbC123"
    cfg = isolated.build_config(remote_temp, "http://127.0.0.1:4567/")
    assert cfg["server_url"] == "http://127.0.0.1:4567"
    for field in ("socket_path", "kodi_db_dir", "staging_dir", "map_db_path"):
        assert cfg[field].startswith(remote_temp + "/"), (field, cfg[field])
    isolated.assert_isolated_config(cfg, remote_temp)


def test_assert_isolated_config_rejects_live_paths_and_real_server():
    remote_temp = "/storage/.kodi/temp/jellykodi-e2e-AbC123"
    cfg = isolated.build_config(remote_temp, "http://127.0.0.1:4567")

    escaped = dict(cfg, map_db_path="/storage/.kodi/userdata/plugin/jellykodi_map.db")
    with pytest.raises(RuntimeError):
        isolated.assert_isolated_config(escaped, remote_temp)

    live_addon = dict(cfg, staging_dir="/storage/.kodi/addons/plugin.video.jellykodi/temp")
    with pytest.raises(RuntimeError):
        isolated.assert_isolated_config(live_addon, remote_temp)

    real_server = dict(cfg, server_url="https://jellyfin.darkseid.in")
    with pytest.raises(RuntimeError):
        isolated.assert_isolated_config(real_server, remote_temp)

    external = dict(cfg, socket_path="/tmp/jellykodi.sock")
    with pytest.raises(RuntimeError):
        isolated.assert_isolated_config(external, remote_temp)


def test_parse_snapshot_reads_live_state_fields():
    text = "\n".join([
        "kodi_active=active",
        "kodi_pid=1234",
        "addon_sha=deadbeef",
        "live_file=/storage/.kodi/userdata/Database/MyVideos150.db:1700000000:4096",
        "live_file=/storage/.kodi/userdata/addon_data/plugin.video.jellykodi/jellykodi_map.db:1700000001:1024",
    ])
    snap = isolated.parse_snapshot(text)
    assert snap["kodi_active"] == "active"
    assert snap["kodi_pid"] == "1234"
    assert snap["addon_sha"] == "deadbeef"
    assert snap["live_files"] == [
        "/storage/.kodi/userdata/Database/MyVideos150.db:1700000000:4096",
        "/storage/.kodi/userdata/addon_data/plugin.video.jellykodi/jellykodi_map.db:1700000001:1024",
    ]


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
    box.scp_to(local, "/storage/.kodi/temp/jellykodi-e2e-abc/file")
    assert calls[-1][0] == "scp"
    assert calls[-1][-1] == "root@100.127.197.112:/storage/.kodi/temp/jellykodi-e2e-abc/file"

    box.scp_from("/storage/.kodi/temp/jellykodi-e2e-abc/db", local)
    assert calls[-1][0] == "scp"
    assert calls[-1][-2] == "root@100.127.197.112:/storage/.kodi/temp/jellykodi-e2e-abc/db"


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
