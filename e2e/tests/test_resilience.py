"""Task 11 — resilience (brief Steps 1-8).

Drives the real shim (plugin.video.jellykodi/default.py) and the real
jellykodi-rs daemon against the fake Jellyfin server and asserts only
observable behaviour: daemon restart recovery through ``ipc_call``'s
``wait_daemon`` retry, the bounded daemon-never-starts fail path, offline
Jellyfin status/cached widgets, the HTTP timeout path and its recovery, the
deterministic widget-refresh timeout (Task 2's ``widget_now_timeout_secs``),
socket framing edge cases, and the ``EVENT`` error/unknown-type contract.

One test function per brief step.  The shared fake is session-scoped, so the
autouse ``_pristine_fake`` fixture resets it around every test.
"""

from __future__ import annotations

import json
import os
import socket
import threading
import time
import urllib.request

import pytest

from e2e.harness.addon import load_addon_module
from e2e.harness.ipc import ipc_send
from e2e.harness.sidecar import build_sidecar


# ------------------------------------------------------------ fake control plane


class FakeAdmin:
    """Thin client for the fake Jellyfin /__admin control plane."""

    def __init__(self, base_url: str):
        self.base_url = base_url.rstrip("/")

    def _json(self, path: str, body=None):
        data = None if body is None else json.dumps(body).encode("utf-8")
        request = urllib.request.Request(
            self.base_url + path,
            data=data,
            method="POST" if body is not None else "GET",
            headers={"Content-Type": "application/json"},
        )
        with urllib.request.urlopen(request, timeout=10) as response:
            return json.loads(response.read() or b"null")

    def fault(self, path_needle: str, status: int | None = None, delay_ms: int | None = None):
        return self._json("/__admin/fault", {"path_needle": path_needle, "status": status, "delay_ms": delay_ms})

    def clear_faults(self):
        return self._json("/__admin/faults/clear", {})

    def requests(self) -> list:
        return self._json("/__admin/requests")["requests"]

    def ws_close(self):
        return self._json("/__admin/ws/close", {})

    def reset(self):
        return self._json("/__admin/reset", {})


@pytest.fixture(autouse=True)
def _pristine_fake(fake_jellyfin):
    """Reset the shared session fake around every test in this module.

    The fake is session-scoped and shared across files; the resilience tests
    inject faults and force-drop websockets, so this module always starts and
    ends from the pristine fixture."""
    admin = FakeAdmin(fake_jellyfin.base_url)
    admin.reset()
    yield
    admin.reset()


@pytest.fixture()
def fake_admin(fake_jellyfin):
    """Client for faults, WS drops and request-log inspection.  The autouse
    ``_pristine_fake`` fixture resets the shared fake before and after every
    test, so nothing leaks to other tests or later task files."""
    return FakeAdmin(fake_jellyfin.base_url)


# ------------------------------------------------------------------- helpers


def _poll(check, timeout: float = 30.0, interval: float = 0.2):
    """Poll ``check`` until it returns a truthy value; fail on deadline."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(interval)
    raise AssertionError(f"condition not met within {timeout:.0f}s")


def test_run_plugin_surfaces_unexpected_addon_exceptions(kodi_home, recorder, monkeypatch):
    from e2e.harness import addon as addon_harness

    class _CrashingAddon:
        def main(self):
            raise RuntimeError("unexpected addon crash")

        def _fail_dir(self):
            recorder.end_of_directory.append(
                {"handle": 42, "succeeded": False, "updateListing": False}
            )

    monkeypatch.setattr(
        addon_harness, "load_addon_module", lambda *a, **k: _CrashingAddon()
    )
    with pytest.raises(RuntimeError, match="unexpected addon crash"):
        addon_harness.run_plugin(kodi_home.addon_dir, recorder, {"mode": "widget"})
    assert recorder.end_of_directory[-1]["succeeded"] is False


# ------------------------------------------------- Step 1: restart recovery


def test_sidecar_restart_recovery_renders_after_socket_returns(
    repo_root, kodi_home, fake_jellyfin, sidecar, recorder, run_plugin
):
    # Warm the widget cache and prove the render path end to end first.
    sidecar.send("PRIME_WIDGETS", timeout=90)
    run_plugin({"mode": "widget", "type": "continue_watching"})
    assert recorder.directory_items, "baseline render must produce items"
    recorder.reset()

    sidecar.kill()  # SIGKILL the daemon's process group; nothing respawns it
    with pytest.raises(OSError):
        ipc_send(sidecar.socket_path, "STATUS", timeout=2.0)  # the socket is dead

    # default.py never spawns the daemon (only service.py does), so the test
    # must restart it: a replacement daemon binds a SIBLING socket path, and
    # the shim's path is re-aimed (symlink) only once the replacement's widget
    # cache is warm — the retry must not land on a cold cache and render an
    # empty directory.  The render thread rides the outage the whole time:
    # default.ipc_call retries OSError until wait_daemon's budget expires.
    shim_sock = kodi_home.profile / "jellykodi.sock"
    b_sock = kodi_home.profile / "jellykodi-b.sock"
    sc2 = build_sidecar(repo_root, kodi_home, fake_jellyfin.base_url, socket_path=str(b_sock))
    outcome = {}

    def _render():
        try:
            outcome["module"] = run_plugin({"mode": "widget", "type": "continue_watching"})
        except BaseException as exc:  # surfaced via outcome below
            outcome["error"] = exc

    render = threading.Thread(target=_render, name="widget-render", daemon=True)
    render.start()
    try:
        sc2.wait_ready()

        def _b_widgets_ready():
            try:
                return ipc_send(str(b_sock), "WIDGET continue_watching", timeout=10) or None
            except (OSError, ValueError):
                return None

        _poll(_b_widgets_ready, timeout=30.0)  # replacement cache warm
        os.unlink(shim_sock)
        os.symlink(b_sock.name, shim_sock)  # "the socket returns"
        render.join(timeout=60)
        assert not render.is_alive(), "the widget render must not hang across the restart"
    finally:
        sc2.stop()

    assert "error" not in outcome, outcome.get("error")
    assert recorder.directory_items, "items must render once the retry succeeds"
    eod = recorder.end_of_directory[-1]
    assert eod["succeeded"] is True


# --------------------------------------------- Step 2: daemon never starts


def test_daemon_never_starts_fails_the_directory_bounded(kodi_home, recorder, run_plugin):
    sock = kodi_home.profile / "jellykodi.sock"
    assert not sock.exists(), "this test must run with no daemon socket at all"

    module = load_addon_module(
        "default",
        kodi_home.addon_dir,
        ["plugin://plugin.video.jellykodi", "42", "?mode=widget&type=continue_watching", ""],
        recorder,
    )

    # ipc_call raises OSError exactly when wait_daemon's budget expires —
    # long after the first attempt, and bounded (no hang).
    started = time.monotonic()
    with pytest.raises(OSError):
        module.ipc_call("STATUS", timeout=0.5, wait_daemon=2.0)
    elapsed = time.monotonic() - started
    assert 1.5 <= elapsed < 20, f"OSError must follow the wait_daemon budget, took {elapsed:.1f}s"

    # The full widget render rides the production budget (default.py hardcodes
    # wait_daemon=45s on the widget path — no knob shortens it) and fails the
    # directory through _fail_dir().  The thread join is the no-hang deadline.
    outcome = {}

    def _render():
        try:
            outcome["module"] = run_plugin({"mode": "widget", "type": "continue_watching"})
        except BaseException as exc:  # surfaced via outcome below
            outcome["error"] = exc

    render = threading.Thread(target=_render, name="widget-render", daemon=True)
    render.start()
    render.join(timeout=75)
    assert not render.is_alive(), "the daemon-never-starts render must not hang"
    assert "error" not in outcome, outcome.get("error")
    assert not recorder.directory_items
    eod = recorder.end_of_directory[-1]
    assert eod["succeeded"] is False, "_fail_dir() must record endOfDirectory(succeeded=False)"
    assert eod["updateListing"] is False


# ------------------------------------------------- Step 3: offline Jellyfin


def test_offline_jellyfin_flips_status_and_widgets_stay_cached(fake_admin, sidecar, ipc):
    assert ipc("STATUS")["online"] is True

    # Fault everything, then drop the established WebSocket: the reconnect
    # handshake gets 503 and flips STATUS.online false.
    fake_admin.fault("/", status=503)
    fake_admin.ws_close()
    _poll(lambda: (lambda st: st if st["online"] is False else None)(ipc("STATUS")), timeout=30.0)

    # STATUS.last_error is written by the sync workers on a failed sync (the
    # WS/poll paths only warn), so drive the real recorder: a manual resync
    # fails against the 503s and the failure lands in last_error.
    ipc("RESYNC")
    status = _poll(lambda: (lambda st: st if st["last_error"] else None)(ipc("STATUS")), timeout=30.0)
    assert status["online"] is False
    assert isinstance(status["last_error"], str) and status["last_error"]

    # WIDGET reads stay served from cache — plain lists, no exception.
    for key in ("continue_watching", "recently_added_movies"):
        payload = ipc(f"WIDGET {key}")
        assert isinstance(payload, list), f"{key} must stay a cached list, got {payload!r}"


# -------------------------------------------------- Step 4: HTTP timeout path


def test_http_timeout_surfaces_error_and_next_call_recovers(fake_admin, sidecar, ipc):
    # CONFIG_DEFAULTS pins http_timeout_secs=5 for the sidecar fixture; an
    # 8 s delay on every /Users/u1/Items fetch (substring match also covers
    # /Users/u1/Items/Latest and /Users/u1/Items/{id}) exceeds it.
    fake_admin.fault("/Users/u1/Items", delay_ms=8000)
    reply = ipc("REFRESH_WIDGETS", timeout=30)
    assert set(reply) == {"error"}, reply
    assert reply["error"].startswith("jellyfin http:"), reply  # reqwest timeout -> JellyError::Http

    fake_admin.clear_faults()
    assert ipc("REFRESH_WIDGETS", timeout=90) == {"ok": True}  # the NEXT call recovers
    assert isinstance(ipc("WIDGET continue_watching"), list)


# ------------------------------------------------ Step 5: widget timeout path


def test_widget_refresh_timeout_returns_exact_error(repo_root, kodi_home, fake_jellyfin, fake_admin):
    # Task 2's knob makes this deterministic: the pass is given 1 s.
    sc = build_sidecar(repo_root, kodi_home, fake_jellyfin.base_url, widget_now_timeout_secs=1)
    try:
        sc.wait_ready()
        # 4 s < http_timeout_secs=5, so the fetch itself would succeed — the
        # 1 s widget-now budget must fire first with the exact error string.
        fake_admin.fault("/Users/u1/Items", delay_ms=4000)
        started = time.monotonic()
        reply = sc.send("REFRESH_WIDGETS", timeout=30)
        elapsed = time.monotonic() - started
        assert reply == {"error": "widget refresh timed out"}
        assert elapsed < 15, f"the timeout must surface promptly, took {elapsed:.1f}s"
        fake_admin.clear_faults()
        assert sc.send("REFRESH_WIDGETS", timeout=90) == {"ok": True}
    finally:
        fake_admin.clear_faults()
        sc.stop()


# ------------------------------------------ Step 6: socket framing edge cases


def test_socket_framing_edge_cases_and_listener_survival(sidecar, ipc):
    path = sidecar.socket_path

    def _exchange(payload: bytes, shutdown_write: bool) -> bytes:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(15.0)
            s.connect(path)
            if payload:
                s.sendall(payload)
            if shutdown_write:
                s.shutdown(socket.SHUT_WR)
            chunks = []
            while True:
                part = s.recv(65536)
                if not part:
                    break
                chunks.append(part)
        return b"".join(chunks)

    def _one_json_doc(data: bytes):
        # Every response is exactly ONE newline-terminated JSON document.
        assert data.endswith(b"\n"), data
        assert data.count(b"\n") == 1, data
        return json.loads(data)

    def _listener_survived():
        reply = _one_json_doc(_exchange(b"STATUS\n", shutdown_write=False))
        assert "online" in reply

    # Abuse 1: command without a trailing newline + write-side shutdown —
    # the server still answers.
    doc = _one_json_doc(_exchange(b"STATUS", shutdown_write=True))
    assert "online" in doc
    _listener_survived()

    # Abuse 2: an over-long line (exceeds the 64 KiB IPC line cap).
    doc = _one_json_doc(_exchange(b"x" * 65536 + b"\n", shutdown_write=False))
    assert set(doc) == {"error"}
    assert doc["error"] == "ipc line exceeds 65536 bytes"
    _listener_survived()

    # Abuse 3: a connection that sends nothing then closes.
    assert _exchange(b"", shutdown_write=True) == b""
    _listener_survived()

    # The harness client still works after every abuse.
    assert "online" in ipc("STATUS")


# --------------------------------------------- Step 7: EVENT malformed JSON


def test_event_malformed_json_error_shape_and_daemon_stays_healthy(ipc):
    reply = ipc("EVENT {not json")
    assert set(reply) == {"error"}, reply
    assert reply["error"].startswith("json: "), reply  # JellyError::Json display

    status = ipc("STATUS")
    assert status["online"] is True
    assert isinstance(ipc("WIDGET continue_watching"), list)


# --------------------------------------- Step 8: unknown EVENT type (no HTTP)


def test_unknown_event_type_is_ok_and_makes_no_jellyfin_calls(
    repo_root, kodi_home, fake_jellyfin, fake_admin
):
    # --ipc-only: no sync workers, so the fake's request log is quiet apart
    # from the one-time startup ping and WebSocket handshake.
    sc = build_sidecar(repo_root, kodi_home, fake_jellyfin.base_url, ipc_only=True)
    try:
        sc.wait_ready()
        _poll(
            lambda: True if any(r["path"] == "/socket" for r in fake_admin.requests()) else None,
            timeout=15.0,
        )
        before = fake_admin.requests()
        time.sleep(0.5)  # observation window: background traffic must be settled
        assert fake_admin.requests() == before, "request log must be quiet before the EVENT"

        reply = sc.send('EVENT {"event":"bogus","item_id":"jf-movie-1080"}')
        assert reply == {"ok": True}

        time.sleep(1.0)  # observation window: a bogus event must trigger nothing
        after = fake_admin.requests()
        assert after == before, f"an unknown event must make no Jellyfin calls: {after[len(before):]}"
    finally:
        sc.stop()
