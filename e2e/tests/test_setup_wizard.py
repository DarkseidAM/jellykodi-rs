from __future__ import annotations

import json
import os
import sqlite3
import subprocess
import time
import urllib.request
from unittest.mock import patch

import pytest

from e2e.harness.addon import ServiceRunner, seed_service_config
from e2e.harness.kodi_db import scalar
from e2e.harness.sidecar import build_sidecar


class _Admin:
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

    def _get(self, path: str) -> dict:
        with urllib.request.urlopen(self.base_url + path, timeout=10) as resp:
            return json.loads(resp.read())

    def reset(self):
        return self._post("/__admin/reset", {})

    def auth(self, **kwargs):
        return self._post("/__admin/auth", kwargs)

    def quickconnect(self, **kwargs):
        return self._post("/__admin/quickconnect", kwargs)

    def requests(self) -> list[dict]:
        return self._get("/__admin/requests")["requests"]


@pytest.fixture(autouse=True)
def _pristine_fake(fake_jellyfin):
    admin = _Admin(fake_jellyfin.base_url)
    admin.reset()
    try:
        yield
    finally:
        admin.reset()


@pytest.fixture(autouse=True)
def _stub_discovery():
    """Keep UDP discovery deterministic so selection 0 always means manual entry."""
    real_run = subprocess.run

    def run(cmd, *args, **kwargs):
        if isinstance(cmd, (list, tuple)) and "discover" in cmd:
            return subprocess.CompletedProcess(cmd, 0, stdout="[]\n", stderr="")
        return real_run(cmd, *args, **kwargs)

    with patch("subprocess.run", side_effect=run):
        yield


def _poll(check, *, timeout=30.0, interval=0.1, what="condition"):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            value = check()
        except sqlite3.OperationalError:
            value = None
        if value:
            return value
        time.sleep(interval)
    raise AssertionError(f"timed out waiting for {what}")


def test_setup_wizard_password_login_saves_config_and_starts_daemon(
    kodi_home, recorder, run_plugin, fake_jellyfin
):
    admin = _Admin(fake_jellyfin.base_url)
    admin.auth(
        enforced=True,
        username="alice",
        app_password="app-pw-1",
        user_id="u1",
        valid_tokens=[],
    )
    recorder.select_answers.extend([0, 1, 0])
    recorder.keyboard_answers.extend([fake_jellyfin.base_url, "app-pw-1"])

    run_plugin({"mode": "setup_wizard"})

    cfg_path = kodi_home.profile / "config.json"
    assert cfg_path.is_file()
    assert os.stat(cfg_path).st_mode & 0o777 == 0o600
    cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
    assert cfg["server_url"] == fake_jellyfin.base_url
    assert cfg["server_id"] == "jf-server"
    assert cfg["user_id"] == "u1"
    assert cfg["username"] == "alice"
    assert cfg["app_password"] == "app-pw-1"
    assert cfg["access_token"].startswith("e2e-minted-")
    assert recorder.settings["server_url"] == fake_jellyfin.base_url
    assert recorder.settings["user_id"] == "u1"
    assert recorder.settings["access_token"].startswith("e2e-minted-")
    assert (kodi_home.profile / ".restart_daemon").exists()
    assert any(
        later.get("hidden") is True for later in recorder.keyboard_inputs
    )

    runner = ServiceRunner(kodi_home, recorder).start()
    try:
        status = runner.wait_ready(timeout=30.0)
        assert status["online"] is True
        assert status["server"] == fake_jellyfin.base_url
    finally:
        runner.stop()


def test_setup_wizard_quick_connect_uses_post_initiate_and_stores_token_only(
    kodi_home, recorder, run_plugin, fake_jellyfin
):
    admin = _Admin(fake_jellyfin.base_url)
    admin.auth(
        enforced=True,
        username="alice",
        app_password="",
        user_id="u1",
        valid_tokens=[],
    )
    admin.quickconnect(auto_authorize=True)
    recorder.select_answers.extend([0, 0])
    recorder.keyboard_answers.append(fake_jellyfin.base_url)

    run_plugin({"mode": "setup_wizard"})

    cfg = json.loads((kodi_home.profile / "config.json").read_text(encoding="utf-8"))
    assert cfg["server_url"] == fake_jellyfin.base_url
    assert cfg["server_id"] == "jf-server"
    assert cfg["user_id"] == "u1"
    assert cfg["username"] == ""
    assert cfg["app_password"] == ""
    assert cfg["access_token"].startswith("e2e-minted-")

    reqs = admin.requests()
    initiates = [r for r in reqs if r["path"] == "/QuickConnect/Initiate"]
    assert initiates and all(r["method"] == "POST" for r in initiates)
    assert not any(
        r["method"] == "GET" and r["path"] == "/QuickConnect/Initiate" for r in reqs
    )
    assert any(r["path"] == "/Users/AuthenticateWithQuickConnect" for r in reqs)
    prompt_messages = [
        event.get("message", "")
        for event in recorder.progress_events
        if event.get("type") == "update"
    ]
    assert any("000001" in message for message in prompt_messages)

    runner = ServiceRunner(kodi_home, recorder).start()
    try:
        status = runner.wait_ready(timeout=30.0)
        assert status["online"] is True
    finally:
        runner.stop()


def test_setup_wizard_passwordless_login_starts_daemon(
    kodi_home, recorder, run_plugin, fake_jellyfin
):
    admin = _Admin(fake_jellyfin.base_url)
    admin.auth(
        enforced=True,
        username="alice",
        app_password="",
        user_id="u1",
        valid_tokens=[],
    )
    recorder.select_answers.extend([0, 1, 0])
    recorder.keyboard_answers.extend([fake_jellyfin.base_url, ""])

    run_plugin({"mode": "setup_wizard"})

    cfg = json.loads((kodi_home.profile / "config.json").read_text(encoding="utf-8"))
    assert cfg["server_url"] == fake_jellyfin.base_url
    assert cfg["user_id"] == "u1"
    assert cfg["access_token"].startswith("e2e-minted-")
    assert cfg["username"] == ""
    assert cfg["app_password"] == ""

    runner = ServiceRunner(kodi_home, recorder).start()
    try:
        status = runner.wait_ready(timeout=30.0)
        assert status["online"] is True
    finally:
        runner.stop()


def test_setup_wizard_unreadable_library_stops_before_saving_config(
    kodi_home, recorder, run_plugin, fake_jellyfin
):
    admin = _Admin(fake_jellyfin.base_url)
    admin.auth(
        enforced=True,
        username="alice",
        app_password="app-pw-1",
        user_id="u1",
        valid_tokens=[],
    )
    # A directory at the map DB path makes the library inspection fail.
    (kodi_home.profile / "jellykodi_map.db").mkdir()
    recorder.select_answers.extend([0])
    recorder.keyboard_answers.append(fake_jellyfin.base_url)

    run_plugin({"mode": "setup_wizard"})

    assert not (kodi_home.profile / "config.json").exists()
    assert any(
        "setup failed code=library_read_failed" in message
        for _, message in recorder.logs
    ), recorder.logs
    assert not any(
        dialog.get("type") == "select"
        and dialog.get("heading") == "Sign in to Jellyfin"
        for dialog in recorder.dialogs
    ), recorder.dialogs


def test_service_recovers_from_malformed_url_config(
    kodi_home, recorder, run_plugin, fake_jellyfin
):
    seed_service_config(kodi_home, "http://[::1", user_id="u1", access_token="tok")
    runner = ServiceRunner(kodi_home, recorder).start()
    try:
        _poll(
            lambda: any("setup required" in message for _, message in recorder.logs),
            what="service reports setup required for malformed URL",
        )
        assert not (kodi_home.profile / "jellykodi.sock").exists()
        seed_service_config(kodi_home, fake_jellyfin.base_url)
        (kodi_home.profile / ".restart_daemon").touch()
        status = _poll(
            lambda: _status_if_online(runner),
            what="daemon starts after corrected config",
        )
        assert status["online"] is True
    finally:
        runner.stop()


def test_service_waits_for_complete_config_before_spawning(
    kodi_home, recorder, run_plugin, fake_jellyfin
):
    runner = ServiceRunner(kodi_home, recorder).start()
    try:
        _poll(
            lambda: any(
                "setup required" in message for _, message in recorder.logs
            ),
            what="service reports setup required",
        )
        assert not (kodi_home.profile / "config.json").exists()
        assert not (kodi_home.profile / "jellykodi.sock").exists()

        seed_service_config(kodi_home, fake_jellyfin.base_url)
        (kodi_home.profile / ".restart_daemon").touch()
        status = _poll(
            lambda: _status_if_online(runner),
            what="daemon starts after complete config",
        )
        assert status["online"] is True
    finally:
        runner.stop()


def _status_if_online(runner):
    from e2e.harness.ipc import ipc_send

    try:
        status = ipc_send(runner.socket_path, "STATUS", timeout=5.0)
    except (OSError, ValueError):
        return None
    if isinstance(status, dict) and status.get("online"):
        return status
    return None


def test_same_server_address_edit_rewrites_art_without_full_resync(
    repo_root, kodi_home, fake_jellyfin
):
    old_url = fake_jellyfin.base_url
    sc = build_sidecar(repo_root, kodi_home, old_url)
    try:
        sc.wait_ready(timeout=30.0)
        map_db = kodi_home.profile / "jellykodi_map.db"
        video_db = kodi_home.database / "MyVideos150.db"
        before_count = _poll(
            lambda: scalar(map_db, "SELECT COUNT(*) FROM map") or 0,
            what="initial map rows",
        )
        _poll(
            lambda: scalar(video_db, "SELECT COUNT(*) FROM art") or 0,
            what="initial art rows",
        )
        before_full = scalar(
            map_db, "SELECT v FROM meta WHERE k='last_full_sync'"
        )
        old_art = scalar(
            video_db,
            "SELECT url FROM art WHERE url LIKE ? LIMIT 1",
            (old_url + "/%",),
        )
        assert old_art and old_art.startswith(old_url)
        identity = (
            scalar(map_db, "SELECT v FROM meta WHERE k='server_id'"),
            scalar(map_db, "SELECT v FROM meta WHERE k='user_id'"),
        )
        assert identity == ("jf-server", "u1")
    finally:
        sc.stop()

    new_url = old_url.replace("127.0.0.1", "localhost", 1)
    sc2 = build_sidecar(repo_root, kodi_home, new_url)
    try:
        sc2.wait_ready(timeout=30.0)
        _poll(
            lambda: scalar(
                video_db,
                "SELECT COUNT(*) FROM art WHERE url LIKE ?",
                (new_url + "/%",),
            )
            or 0,
            what="rewritten art URLs",
        )
        _poll(
            lambda: scalar(map_db, "SELECT v FROM meta WHERE k='server_url'")
            == new_url,
            what="map identity updated after artwork rewrite",
        )
        _poll(
            lambda: (
                (lambda st: bool(st) and not st.get("syncing"))(_status_if_online(sc2))
            ),
            what="sync idle after address edit",
        )
        after_count = scalar(map_db, "SELECT COUNT(*) FROM map") or 0
        after_full = scalar(
            map_db, "SELECT v FROM meta WHERE k='last_full_sync'"
        )
        assert after_count == before_count
        assert after_full == before_full
        assert scalar(map_db, "SELECT v FROM meta WHERE k='server_url'") == new_url
        still_old = scalar(
            video_db,
            "SELECT COUNT(*) FROM art WHERE url LIKE ?",
            (old_url + "/%",),
        )
        assert still_old == 0
    finally:
        sc2.stop()


def test_different_server_id_rebuilds_in_place_and_updates_identity(
    repo_root, kodi_home, fake_jellyfin
):
    admin = _Admin(fake_jellyfin.base_url)
    sc = build_sidecar(repo_root, kodi_home, fake_jellyfin.base_url)
    try:
        sc.wait_ready(timeout=30.0)
        map_db = kodi_home.profile / "jellykodi_map.db"
        before_count = _poll(
            lambda: scalar(map_db, "SELECT COUNT(*) FROM map") or 0,
            what="initial map rows",
        )
        before_full = scalar(map_db, "SELECT v FROM meta WHERE k='last_full_sync'")
        assert scalar(map_db, "SELECT v FROM meta WHERE k='server_id'") == "jf-server"
    finally:
        sc.stop()

    backup = kodi_home.database / "MyVideos150.db.jellykodi.bak"
    sentinel = b"older-user-recovery-point"
    backup.write_bytes(sentinel)
    identity_backup = kodi_home.database / "MyVideos150.db.jellykodi.identity.bak"
    if identity_backup.exists():
        identity_backup.unlink()

    admin.auth(server_id="jf-server-2")
    sc2 = build_sidecar(repo_root, kodi_home, fake_jellyfin.base_url)
    try:
        sc2.wait_ready(timeout=30.0)
        _poll(
            lambda: scalar(map_db, "SELECT v FROM meta WHERE k='server_id'")
            == "jf-server-2",
            what="map identity updated after rebuild",
        )
        _poll(
            lambda: scalar(map_db, "SELECT v FROM meta WHERE k='last_full_sync'")
            != before_full,
            what="full sync timestamp advanced",
        )
        assert scalar(map_db, "SELECT COUNT(*) FROM map") == before_count
        assert backup.read_bytes() == sentinel
        assert identity_backup.exists()
    finally:
        sc2.stop()


def test_failed_identity_rebuild_keeps_existing_map_and_identity(
    repo_root, kodi_home, fake_jellyfin
):
    admin = _Admin(fake_jellyfin.base_url)
    sc = build_sidecar(repo_root, kodi_home, fake_jellyfin.base_url)
    try:
        sc.wait_ready(timeout=30.0)
        map_db = kodi_home.profile / "jellykodi_map.db"
        _poll(
            lambda: scalar(map_db, "SELECT COUNT(*) FROM map") or 0,
            what="initial map rows",
        )
        before_count = scalar(map_db, "SELECT COUNT(*) FROM map")
        assert scalar(map_db, "SELECT v FROM meta WHERE k='server_id'") == "jf-server"
    finally:
        sc.stop()

    backup = kodi_home.database / "MyVideos150.db.jellykodi.bak"
    sentinel = b"older-user-recovery-point"
    backup.write_bytes(sentinel)
    admin.auth(server_id="jf-server-2")
    admin._post(
        "/__admin/fault",
        {"path_needle": "EnableTotalRecordCount=true", "status": 500},
    )
    sc2 = build_sidecar(repo_root, kodi_home, fake_jellyfin.base_url)
    try:
        sc2.wait_ready(timeout=30.0)

        def rebuild_failed():
            st = sc2.send("STATUS")
            return not st.get("syncing") and "500" in str(
                st.get("last_error") or ""
            )

        _poll(
            rebuild_failed,
            what="identity rebuild full-sync attempt failed",
        )
        assert scalar(map_db, "SELECT COUNT(*) FROM map") == before_count
        assert scalar(map_db, "SELECT v FROM meta WHERE k='server_id'") == "jf-server"
        assert backup.read_bytes() == sentinel
    finally:
        sc2.stop()
