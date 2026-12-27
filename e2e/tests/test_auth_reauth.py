"""E2E tests for JellyfinSecurity (Option A) self-healing auth & token cache."""

from __future__ import annotations

import json
import stat
import time
import urllib.request

import pytest

from e2e.harness.sidecar import Sidecar, build_sidecar, ensure_binary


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

    def requests(self) -> list[dict]:
        return self._get("/__admin/requests")["requests"]

    def state(self) -> dict:
        return self._get("/__admin/state")


@pytest.fixture(autouse=True)
def _pristine_fake(fake_jellyfin):
    admin = _Admin(fake_jellyfin.base_url)
    admin.reset()
    try:
        yield
    finally:
        admin.reset()


def _poll(check, *, timeout=20.0, interval=0.05, what="condition"):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        val = check()
        if val:
            return val
        time.sleep(interval)
    raise AssertionError(f"timed out after {timeout:.1f}s waiting for {what}")


def _auth_requests(admin: _Admin) -> list[dict]:
    return [r for r in admin.requests() if r["path"] == "/Users/AuthenticateByName"]


def test_403_reauth_recovery_and_cache_write(repo_root, kodi_home, fake_jellyfin):
    admin = _Admin(fake_jellyfin.base_url)
    admin.auth(
        enforced=True,
        username="alice",
        app_password="app-pw-1",
        user_id="u1",
        valid_tokens=[],
    )

    sc = build_sidecar(
        repo_root,
        kodi_home,
        fake_jellyfin.base_url,
        access_token="stale-token",
        username="alice",
        app_password="app-pw-1",
        device_id="e2e-pin-dev",
    )
    try:
        status = sc.wait_ready()
        _poll(
            lambda: sc.send("STATUS").get("auth", {}).get("last_refresh") is not None,
            what="auth.last_refresh populated",
        )
        status = sc.send("STATUS")
        assert status["auth"]["state"] == "ok"
        assert status["auth"]["has_app_password"] is True
        assert status["auth"]["error"] is None

        auth_reqs = _auth_requests(admin)
        assert len(auth_reqs) >= 1
        assert 'DeviceId="e2e-pin-dev"' in (auth_reqs[0].get("authorization") or "")

        assert sc.send("REFRESH_WIDGETS") == {"ok": True}
        play = sc.send("PLAY jf-movie-1080")
        assert "ApiKey=e2e-minted-" in play["stream_url"]
        with urllib.request.urlopen(play["stream_url"], timeout=5) as resp:
            assert resp.status == 200
            assert resp.read() == b"jf-video"
        pb_reqs = [
            r for r in admin.requests()
            if r["path"] == "/Items/jf-movie-1080/PlaybackInfo"
        ]
        assert pb_reqs and 'Token="e2e-minted-' in (pb_reqs[-1].get("authorization") or "")

        cache_path = kodi_home.profile / "token_cache.json"
        assert cache_path.is_file()
        mode = stat.S_IMODE(cache_path.stat().st_mode)
        assert mode == 0o600
        cached = json.loads(cache_path.read_text(encoding="utf-8"))
        assert cached["token"].startswith("e2e-minted-")
    finally:
        sc.stop()


def test_token_cache_reused_across_restart(repo_root, kodi_home, fake_jellyfin):
    admin = _Admin(fake_jellyfin.base_url)
    admin.auth(
        enforced=True,
        username="alice",
        app_password="app-pw-1",
        user_id="u1",
        valid_tokens=[],
    )

    sc = build_sidecar(
        repo_root,
        kodi_home,
        fake_jellyfin.base_url,
        access_token="stale-token",
        username="alice",
        app_password="app-pw-1",
    )
    try:
        sc.wait_ready()
        _poll(
            lambda: (kodi_home.profile / "token_cache.json").is_file(),
            what="token_cache.json written",
        )
        play1 = sc.send("PLAY jf-movie-1080")
        assert "ApiKey=e2e-minted-" in play1["stream_url"]
        with urllib.request.urlopen(play1["stream_url"], timeout=5) as resp:
            assert resp.status == 200
            assert resp.read() == b"jf-video"
    finally:
        sc.stop()

    auth_count_before = len(_auth_requests(admin))

    # Restart with the exact same config.json (not rewritten, so cache mtime >= config mtime).
    sc2 = Sidecar(
        binary=ensure_binary(repo_root),
        config_path=kodi_home.profile / "config.json",
        socket_path=str(kodi_home.profile / "jellykodi.sock"),
        profile_dir=kodi_home.profile,
        kodi_db_dir=kodi_home.database,
        map_db_path=kodi_home.profile / "jellykodi_map.db",
        log_path=kodi_home.profile / "daemon.log",
        server_url=fake_jellyfin.base_url,
    )
    try:
        sc2.wait_ready()
        play2 = sc2.send("PLAY jf-movie-1080")
        assert "ApiKey=e2e-minted-" in play2["stream_url"]
        with urllib.request.urlopen(play2["stream_url"], timeout=5) as resp:
            assert resp.status == 200
            assert resp.read() == b"jf-video"
        assert len(_auth_requests(admin)) == auth_count_before
    finally:
        sc2.stop()


def test_mid_run_token_revocation_recovers_single_flight(repo_root, kodi_home, fake_jellyfin):
    admin = _Admin(fake_jellyfin.base_url)
    admin.auth(
        enforced=True,
        username="alice",
        app_password="app-pw-1",
        user_id="u1",
        valid_tokens=[],
    )

    sc = build_sidecar(
        repo_root,
        kodi_home,
        fake_jellyfin.base_url,
        access_token="",
        username="alice",
        app_password="app-pw-1",
    )
    try:
        sc.wait_ready()
        _poll(lambda: admin.state()["ws_clients"] == 1, what="initial ws connection")
        auth_before = len(_auth_requests(admin))

        # Revoke all valid tokens and drop WS so both HTTP and WS see 403.
        admin.auth(revoke=True)
        admin._post("/__admin/ws/close", {})

        assert sc.send("REFRESH_WIDGETS") == {"ok": True}
        _poll(lambda: admin.state()["ws_clients"] == 1, what="ws reconnected after reauth")
        assert len(_auth_requests(admin)) == auth_before + 1
        assert sc.send("STATUS")["auth"]["state"] == "ok"
    finally:
        sc.stop()


def test_wrong_app_password_backs_off_and_stays_alive(repo_root, kodi_home, fake_jellyfin):
    admin = _Admin(fake_jellyfin.base_url)
    admin.auth(
        enforced=True,
        username="alice",
        app_password="correct-password",
        user_id="u1",
        valid_tokens=[],
    )

    sc = build_sidecar(
        repo_root,
        kodi_home,
        fake_jellyfin.base_url,
        access_token="",
        username="alice",
        app_password="wrong-password",
        reauth_initial_backoff_ms=200,
        reauth_max_backoff_ms=1000,
    )
    try:
        def _poll_status_error():
            try:
                s = sc.send("STATUS", timeout=2.0)
            except (OSError, ValueError):
                return None
            return s if s.get("auth", {}).get("state") == "error" else None

        st = _poll(_poll_status_error, what="auth.state == error")
        assert st["auth"]["error"]
        assert st["auth"]["has_app_password"] is True
        assert sc.is_running()

        time.sleep(0.35)
        assert sc.is_running()
        assert len(_auth_requests(admin)) <= 4
        assert sc.send("STATUS")["auth"]["state"] == "error"
    finally:
        sc.stop()
