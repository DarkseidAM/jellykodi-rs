"""Task 10 — playback reporting and Up Next signalling (task-10-brief.md).

One test function per brief step (Steps 2-5), driven through the REAL
service.py running under ServiceRunner: ``run_service()`` runs on a daemon
thread and its REAL ``subprocess.Popen`` spawns jellykodi-rs, so every
``onAVStarted``/``onPlayBack*`` callback below travels the production path —
shim callback -> ``notify_daemon`` EVENT over the Unix socket -> daemon ->
``POST /Sessions/Playing{,/Progress,/Stopped}`` on the fake Jellyfin.

Playback positions are scripted through ``recorder.player_values`` (the
``xbmc.Player`` stub's scripted return values), and the session lives in the
window props ``jellykodi.item_id`` / ``jellykodi.play_session_id`` the shim
captures at ``onAVStarted``.

Step 4's skip leg asserts the brief exactly: the whole Up Next round trip is
skipped when ``System.HasAddon(service.upnext)`` is ``"false"``.  The shim IS
gated on that cond (``service.py``'s ``_notify_upnext`` consults it and skips
the send *and* the payload consumption); that test pins the gate.

All waits are polls with deadlines; the shared session fake is restored via
``POST /__admin/reset`` + ``/__admin/faults/clear`` in fixture teardown.
"""

from __future__ import annotations

import base64
import json
import time
import urllib.request

import pytest

from e2e.harness.addon import ServiceRunner, seed_service_config
from e2e.harness.ipc import ipc_send
from e2e.harness.sidecar import ensure_binary

TICKS = 10_000_000

ITEM = "jf-movie-1080"
SESSION = "jf-ps-report-1"
SOURCE = "jf-ms-report-1"
DURATION = 100.0

# The sticky play URLs the shim's _sticky_play_url must rebuild from each
# payload's play_info (URL-encoded name/tier/hdr exactly as default.py emits).
HEX_PLAY_URL = (
    "plugin://plugin.video.jellykodi/?mode=play"
    "&id=jf-ep-next&resume=false&auto_version=true"
    "&prefer_name=1080p%20AVC%20AAC&prefer_tier=1080&prefer_hdr="
    "&account_key=jf-server%7Cu1"
)
B64_PLAY_URL = (
    "plugin://plugin.video.jellykodi/?mode=play"
    "&id=jf-ep-b64&resume=false&auto_version=true"
    "&prefer_name=4K%20Remux&prefer_tier=2160&prefer_hdr=dolbyvision"
    "&account_key=jf-server%7Cu1"
)


# ------------------------------------------------------------ fake control plane


def _admin_post(base_url: str, path: str) -> dict:
    req = urllib.request.Request(
        base_url.rstrip("/") + path, data=b"{}", method="POST",
        headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=10) as resp:
        return json.loads(resp.read())


@pytest.fixture(autouse=True)
def _pristine_fake(fake_jellyfin):
    """Reset the shared session fake around every test in this module."""
    base = fake_jellyfin.base_url
    _admin_post(base, "/__admin/reset")
    try:
        yield
    finally:
        _admin_post(base, "/__admin/faults/clear")
        _admin_post(base, "/__admin/reset")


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


@pytest.fixture()
def service_runner(repo_root, kodi_home, recorder, fake_jellyfin):
    """The real service.py run_service() on a thread, daemon spawned for real."""
    kodi_home.install_addon(repo_root, ensure_binary(repo_root))
    seed_service_config(kodi_home, fake_jellyfin.base_url)
    runner = ServiceRunner(kodi_home, recorder).start()
    try:
        runner.wait_ready()
        yield runner
    finally:
        runner.stop()


def _set_session(recorder, item=ITEM, session=SESSION, source=SOURCE, duration=DURATION):
    """Window props a Kodi playback sets before AV starts (default.py resolve)."""
    recorder.window_props.update({
        "jellykodi.item_id": item,
        "jellykodi.play_session_id": session,
        "jellykodi.media_source_id": source,
        "jellykodi.duration": str(duration),
    })


def _wait_report(fake, path, item_id, **body_matches):
    """Wait for the POST `path` carrying `item_id` and `body_matches`, return it."""

    def find():
        for req in fake.requests:
            body = req.get("body") or {}
            if req["method"] != "POST" or req["path"] != path:
                continue
            if body.get("ItemId") != item_id:
                continue
            if all(body.get(k) == v for k, v in body_matches.items()):
                return body
        return None

    return _poll(find, what=f"POST {path} for {item_id} {body_matches}")


def _upnext_payload(item_id, name, tier, hdr, play_url):
    """The Task 6 Up Next payload shape (hex-encoded by the caller)."""
    return {
        "current_episode": {"episodeid": ITEM, "title": "JF Sample Movie 1080"},
        "next_episode": {"episodeid": item_id, "title": name},
        "play_url": play_url,
        "play_info": _play_info(item_id, name, tier, hdr),
    }


def _play_info(item_id, name, tier, hdr):
    """The play_info dict Up Next echoes back in the play_action notification
    (the inbound blob the shim's UpNextMonitor decodes: item_id + sticky prefs)."""
    return {
        "item_id": item_id,
        "auto_resume": False,
        "force_transcode": False,
        "prefer_name": name,
        "prefer_tier": tier,
        "account_key": "jf-server|u1",
        "prefer_hdr": hdr,
    }


# --------------------------------------------------- Step 2: reporting lifecycle


def test_reporting_lifecycle_playing_progress_stopped(service_runner, recorder, fake_jellyfin):
    runner = service_runner
    _set_session(recorder)
    recorder.player_values.update({
        "isPlayingVideo": True,
        "getPlayingFile": "",
        "getTotalTime": DURATION,
        "getTime": 0.0,
    })

    # onAVStarted -> POST /Sessions/Playing: the exact body keys/values the
    # brief lists.  Position 0 must carry NO PositionTicks at all — a zero
    # PositionTicks would wipe the server-side bookmark.
    runner.player.onAVStarted()
    started = _wait_report(fake_jellyfin, "/Sessions/Playing", ITEM)
    assert started["ItemId"] == ITEM
    assert started["PlayMethod"] == "DirectPlay"
    assert started["PlaySessionId"] == SESSION
    assert started["CanSeek"] is True
    assert started["IsMuted"] is False
    assert started["QueueableMediaTypes"] == "Video"
    assert "PositionTicks" not in started, started

    # onPlayBackPaused -> Progress "Pause"; ticks = seconds x 10 000 000.
    recorder.player_values["getTime"] = 30.0
    runner.player.onPlayBackPaused()
    paused = _wait_report(
        fake_jellyfin, "/Sessions/Playing/Progress", ITEM,
        EventName="Pause", PositionTicks=30 * TICKS,
    )
    assert paused["EventName"] == "Pause"
    assert paused["PositionTicks"] == 30 * TICKS

    # onPlayBackResumed -> Progress "TimeUpdate".
    recorder.player_values["getTime"] = 31.0
    runner.player.onPlayBackResumed()
    resumed = _wait_report(
        fake_jellyfin, "/Sessions/Playing/Progress", ITEM,
        EventName="TimeUpdate", PositionTicks=31 * TICKS,
    )
    assert resumed["EventName"] == "TimeUpdate"
    assert resumed["PositionTicks"] == 31 * TICKS

    # onPlayBackSeek(75_000 ms -> 75.0 s) -> Progress "TimeUpdate" at 750M
    # ticks.  getTime() is scripted to the same 75.0 s so the tick math is
    # seconds x 10 000 000 whichever resolution path the shim takes.
    recorder.player_values["getTime"] = 75.0
    runner.player.onPlayBackSeek(75_000, 75_000)
    seeked = _wait_report(
        fake_jellyfin, "/Sessions/Playing/Progress", ITEM,
        EventName="TimeUpdate", PositionTicks=75 * TICKS,
    )
    assert seeked["PositionTicks"] == 75 * TICKS

    # onPlayBackStopped -> Stopped with the final position (75 s, where the
    # seek left playback).
    runner.player.onPlayBackStopped()
    stopped = _wait_report(
        fake_jellyfin, "/Sessions/Playing/Stopped", ITEM, PositionTicks=75 * TICKS,
    )
    assert stopped["ItemId"] == ITEM
    assert stopped["PositionTicks"] == 75 * TICKS
    assert stopped["Failed"] is False
    assert stopped["NextMediaType"] is None


def test_playback_error_reports_failed_stop(service_runner, recorder, fake_jellyfin):
    runner = service_runner
    _set_session(recorder)
    runner.player.onPlayBackError()
    stopped = _wait_report(
        fake_jellyfin, "/Sessions/Playing/Stopped", ITEM, Failed=True,
    )
    assert stopped["Failed"] is True
    assert stopped["NextMediaType"] is None


def test_playback_ended_reports_next_media_type(service_runner, recorder, fake_jellyfin):
    runner = service_runner
    _set_session(recorder)
    recorder.window_props["jellykodi.series_id"] = "show"
    recorder.window_props["jellykodi.next_media_type"] = "Video"
    recorder.player_values.update({
        "isPlayingVideo": True,
        "getPlayingFile": "",
        "getTotalTime": DURATION,
        "getTime": DURATION,
    })
    runner.player.onPlayBackEnded()
    stopped = _wait_report(
        fake_jellyfin,
        "/Sessions/Playing/Stopped",
        ITEM,
        PositionTicks=int(DURATION) * TICKS,
    )
    assert stopped["NextMediaType"] == "Video"


def test_premature_playback_ended_reports_current_position(service_runner, recorder, fake_jellyfin):
    """A truncated HTTP stream makes Kodi fire onPlayBackEnded() well short of
    completion; the shim must report the real position instead of duration."""
    runner = service_runner
    _set_session(recorder)
    recorder.player_values.update({
        "isPlayingVideo": True,
        "getPlayingFile": "",
        "getTotalTime": DURATION,
        "getTime": 0.0,
    })

    runner.player.onAVStarted()
    _wait_report(fake_jellyfin, "/Sessions/Playing", ITEM)

    recorder.player_values["getTime"] = 60.0
    runner.player.onPlayBackSeek(60_000, 60_000)
    _wait_report(
        fake_jellyfin, "/Sessions/Playing/Progress", ITEM,
        EventName="TimeUpdate", PositionTicks=60 * TICKS,
    )

    runner.player.onPlayBackEnded()
    stopped = _wait_report(
        fake_jellyfin, "/Sessions/Playing/Stopped", ITEM, PositionTicks=60 * TICKS,
    )
    assert stopped["ItemId"] == ITEM
    assert stopped["PositionTicks"] == 60 * TICKS


def test_playback_ended_refreshes_stale_position_before_classifying(
    service_runner, recorder, fake_jellyfin
):
    """A natural end can land after the loop's last 2s sample, leaving the cached
    position below the completion threshold. With playback no longer flagged as
    playing the loop stops resampling, so the cached position stays at the seek
    point; the callback must still read the live getTime() (the true end) and
    report completion at duration instead of a premature stop."""
    runner = service_runner
    _set_session(recorder)
    recorder.player_values.update({
        "isPlayingVideo": True,
        "getPlayingFile": "",
        "getTotalTime": DURATION,
        "getTime": 0.0,
    })

    runner.player.onAVStarted()
    _wait_report(fake_jellyfin, "/Sessions/Playing", ITEM)

    # Seek to 60s so the cached position lags a later natural end.
    recorder.player_values["getTime"] = 60.0
    runner.player.onPlayBackSeek(60_000, 60_000)
    _wait_report(
        fake_jellyfin, "/Sessions/Playing/Progress", ITEM,
        EventName="TimeUpdate", PositionTicks=60 * TICKS,
    )

    # Natural end: stop the loop resampling, then deterministically wait until
    # the loop observes isPlayingVideo() == False before moving getTime to the
    # true end. The loop is single-threaded, so an iteration that recorded False
    # has already finished any earlier getTime() call; current_pos therefore
    # stays at the stale 60s until onPlayBackEnded() refreshes it.
    seen = len(recorder.player_calls)
    recorder.player_values["isPlayingVideo"] = False

    def loop_observed_stop():
        return any(
            call["method"] == "isPlayingVideo" and call["result"] is False
            for call in recorder.player_calls[seen:]
        )

    _poll(loop_observed_stop, what="service loop observing isPlayingVideo() == False")
    recorder.player_values["getTime"] = DURATION
    runner.player.onPlayBackEnded()

    stopped = _wait_report(
        fake_jellyfin, "/Sessions/Playing/Stopped", ITEM,
        PositionTicks=int(DURATION) * TICKS,
    )
    assert stopped["ItemId"] == ITEM
    assert stopped["PositionTicks"] == int(DURATION) * TICKS


# --------------------------------------------- Step 3: stale-callback session guard


def test_stale_stop_callback_does_not_clobber_new_session(service_runner, recorder, fake_jellyfin):
    runner = service_runner
    # Session A is playing and captured on the player (onAVStarted).
    _set_session(recorder)
    recorder.player_values.update({
        "isPlayingVideo": True,
        "getPlayingFile": "",
        "getTotalTime": DURATION,
        "getTime": 0.0,
    })
    runner.player.onAVStarted()
    _wait_report(fake_jellyfin, "/Sessions/Playing", ITEM)

    # Playback A stops and playback B starts immediately: the NEW session's
    # props land before session A's onPlayBackStopped() callback is delivered.
    recorder.window_props.update({
        "jellykodi.item_id": "jf-movie-2160",
        "jellykodi.play_session_id": "jf-ps-new-1",
    })
    runner.player.onPlayBackStopped()  # stale: still belongs to session A

    # The session guard: the new session's props survive the stale cleanup.
    assert recorder.window_props["jellykodi.item_id"] == "jf-movie-2160"
    assert recorder.window_props["jellykodi.play_session_id"] == "jf-ps-new-1"

    # The stale callback reports the OLD item's stop (barrier: the daemon's
    # async report lands), and never a Stopped report for the new item.
    _wait_report(fake_jellyfin, "/Sessions/Playing/Stopped", ITEM)
    stopped_items = [
        (req.get("body") or {}).get("ItemId")
        for req in fake_jellyfin.requests
        if req["method"] == "POST" and req["path"] == "/Sessions/Playing/Stopped"
    ]
    assert "jf-movie-2160" not in stopped_items, stopped_items


# --------------------------------------------------- Step 4: Up Next round trip


def test_upnext_round_trip_sends_once_and_consumes_payload(service_runner, recorder):
    runner = service_runner
    blob = json.dumps(
        _upnext_payload("jf-ep-sib", "1080p AVC AAC", 1080, "", HEX_PLAY_URL)
    ).encode("utf-8").hex()
    _set_session(recorder)
    recorder.window_props["jellykodi.upnext_payload"] = blob
    recorder.player_values.update({
        "isPlayingVideo": True,
        "getPlayingFile": "",
        "getTotalTime": DURATION,
        "getTime": 0.0,
    })

    runner.player.onAVStarted()

    notifies = [c for c in recorder.jsonrpc if c.get("method") == "JSONRPC.NotifyAll"]
    assert len(notifies) == 1, notifies
    assert notifies[0]["params"] == {
        "sender": "plugin.video.jellykodi.SIGNAL",
        "message": "upnext_data",
        "data": [blob],
    }
    # The payload property is CONSUMED (cleared) after the send: a second
    # onAVStarted must not re-send it.
    assert "jellykodi.upnext_payload" not in recorder.window_props
    runner.player.onAVStarted()
    assert [c for c in recorder.jsonrpc if c.get("method") == "JSONRPC.NotifyAll"] == notifies


def test_upnext_notify_skipped_without_upnext_addon(service_runner, recorder):
    """Step 4's skip leg, asserted exactly as the brief specifies: with
    ``System.HasAddon(service.upnext)`` ``"false"`` the whole round trip is
    skipped — no NotifyAll and the payload is left unconsumed.

    Current contract (pinned here): the shim IS gated on the cond —
    ``service.py``'s ``_notify_upnext`` reads ``System.HasAddon`` and skips
    the whole round trip (send AND payload consumption) when Up Next is not
    installed, same cond/polarity as the ``onPlayBackEnded`` ``_play_next``
    gate.  Both assertions below pass against the real shim."""
    runner = service_runner
    recorder.cond_values["System.HasAddon(service.upnext)"] = False
    blob = json.dumps(
        _upnext_payload("jf-ep-sib", "1080p AVC AAC", 1080, "", HEX_PLAY_URL)
    ).encode("utf-8").hex()
    _set_session(recorder)
    recorder.window_props["jellykodi.upnext_payload"] = blob
    recorder.player_values.update({
        "isPlayingVideo": True,
        "getPlayingFile": "",
        "getTotalTime": DURATION,
        "getTime": 0.0,
    })

    runner.player.onAVStarted()

    notifies = [c for c in recorder.jsonrpc if c.get("method") == "JSONRPC.NotifyAll"]
    assert notifies == [], (
        "Step 4 spec: the Up Next NotifyAll must be skipped entirely when "
        f"System.HasAddon(service.upnext) is 'false'; shim sent {notifies!r}"
    )
    assert "jellykodi.upnext_payload" in recorder.window_props, (
        "Step 4 spec: with the round trip skipped the payload property must "
        "not be consumed; the shim cleared it"
    )


# ------------------------------------------------- Step 5: inbound Up Next action


def test_upnext_play_action_hex_base64_and_sender_filter(service_runner, recorder):
    runner = service_runner

    # Hex blob: the play_action notification carries the payload's play_info
    # (what Up Next echoes back); PlayMedia(<url>) must fire with the sticky
    # play_url rebuilt from those preferences.
    hex_blob = json.dumps(
        _play_info("jf-ep-next", "1080p AVC AAC", 1080, ""), ensure_ascii=False
    ).encode("utf-8").hex()
    runner.monitor.onNotification(
        "upnextprovider.signal",
        "Other.plugin.video.jellykodi_play_action",
        json.dumps([hex_blob]),
    )
    assert recorder.builtin_calls("PlayMedia(") == [f"PlayMedia({HEX_PLAY_URL})"]

    # Base64 blob: same handling through the decode fallback.
    b64_blob = base64.b64encode(
        json.dumps(_play_info("jf-ep-b64", "4K Remux", 2160, "dolbyvision")).encode("utf-8")
    ).decode("ascii")
    runner.monitor.onNotification(
        "upnextprovider.signal",
        "Other.plugin.video.jellykodi_play_action",
        json.dumps([b64_blob]),
    )
    assert recorder.builtin_calls("PlayMedia(") == [
        f"PlayMedia({HEX_PLAY_URL})",
        f"PlayMedia({B64_PLAY_URL})",
    ]

    # A non-matching sender is ignored.
    runner.monitor.onNotification(
        "other.sender",
        "Other.plugin.video.jellykodi_play_action",
        json.dumps([hex_blob]),
    )
    assert recorder.builtin_calls("PlayMedia(") == [
        f"PlayMedia({HEX_PLAY_URL})",
        f"PlayMedia({B64_PLAY_URL})",
    ]


def test_transcode_play_method_and_active_encodings_cleanup(
    service_runner, recorder, fake_jellyfin
):
    runner = service_runner
    _poll(
        lambda: [m for _, m in recorder.logs if "primed widgets + ReloadSkin" in m],
        what="initial widget prime",
    )
    play = ipc_send(runner.socket_path, f"PLAY {ITEM}")
    session_id = play["play_session_id"]
    assert session_id
    _set_session(recorder, session=session_id)
    recorder.window_props["jellykodi.play_method"] = "Transcode"
    recorder.player_values.update({
        "isPlayingVideo": True,
        "getPlayingFile": "",
        "getTotalTime": DURATION,
        "getTime": 0.0,
    })

    runner.player.onAVStarted()
    started = _wait_report(fake_jellyfin, "/Sessions/Playing", ITEM)
    assert started["PlayMethod"] == "Transcode"
    _poll(
        lambda: session_id in fake_jellyfin.active_encodings,
        what="tracked Transcode active encoding",
    )

    recorder.player_values["getTime"] = 25.0
    runner.player.onPlayBackPaused()
    paused = _wait_report(
        fake_jellyfin, "/Sessions/Playing/Progress", ITEM,
        EventName="Pause", PositionTicks=25 * TICKS,
    )
    assert paused["PlayMethod"] == "Transcode"

    recorder.player_values["getTime"] = 40.0
    requests_before_stop = len(fake_jellyfin.requests)
    fake_jellyfin.set_fault("/Videos/ActiveEncodings", gate=True)
    try:
        runner.player.onPlayBackStopped()
        stopped = _wait_report(
            fake_jellyfin, "/Sessions/Playing/Stopped", ITEM, PositionTicks=40 * TICKS,
        )
        assert stopped["PlayMethod"] == "Transcode"

        def find_delete():
            for req in fake_jellyfin.requests:
                if req["method"] == "DELETE" and req["path"] == "/Videos/ActiveEncodings":
                    return req
            return None

        delete_req = _poll(find_delete, what="DELETE /Videos/ActiveEncodings on transcode stop")
        assert delete_req["query"].get("playSessionId") == session_id
        assert delete_req["query"].get("deviceId")
        assert session_id in fake_jellyfin.active_encodings

        def fast_path_refreshed():
            return any(
                req["method"] == "GET"
                and req["path"] in ("/UserItems/Resume", "/Shows/NextUp")
                for req in fake_jellyfin.requests[requests_before_stop:]
            )

        _poll(
            fast_path_refreshed,
            what="stop widget publication while transcode cleanup is gated",
        )
    finally:
        _admin_post(fake_jellyfin.base_url, "/__admin/faults/clear")

    _poll(
        lambda: session_id not in fake_jellyfin.active_encodings,
        what="ActiveEncodings DELETE applied by fake handler",
    )
    assert "jellykodi.play_method" not in recorder.window_props
