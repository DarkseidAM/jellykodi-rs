"""Task 7 — the stop-path instant refresh (brief Steps 5, 6, 8).

Drives ``EVENT`` playback stops through the real jellykodi-rs daemon and
asserts the observable stop-path contract: the optimistic Continue Watching
fast path, the stop-shared read gate (no torn payloads inside the 20 s
window), and the local SQLite writes that land in the async stop pipeline.

One test function per brief step.  The daemon's async stop pipeline is polled
with deadlines throughout (server reports, widget publishes, and the local
MyVideos150.db writes are all asynchronous after the EVENT reply).
"""

from __future__ import annotations

import json
import threading
import time
import urllib.request
from urllib.parse import parse_qs, urlsplit

import pytest

from e2e.harness.kodi_db import rows, scalar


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

    def fault(
        self,
        path_needle: str,
        status: int | None = None,
        delay_ms: int | None = None,
        gate: bool = False,
    ):
        return self._json(
            "/__admin/fault",
            {
                "path_needle": path_needle,
                "status": status,
                "delay_ms": delay_ms,
                "gate": gate,
            },
        )

    def clear_faults(self):
        return self._json("/__admin/faults/clear", {})

    def requests(self) -> list:
        return self._json("/__admin/requests")["requests"]

    def state(self) -> dict:
        return self._json("/__admin/state")

    def reset(self):
        return self._json("/__admin/reset", {})


@pytest.fixture(autouse=True)
def _pristine_fake(fake_jellyfin):
    """Reset the shared session fake around every test in this module.

    The fake is session-scoped and shared across files; the stop tests mutate
    it (playback reports, faults), so this module always starts and ends from
    the pristine fixture."""
    admin = FakeAdmin(fake_jellyfin.base_url)
    admin.reset()
    yield
    admin.reset()


@pytest.fixture()
def fake_admin(fake_jellyfin):
    """Client for faults and request-log inspection.  The autouse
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


def _wait_synced(ipc, timeout: float = 30.0) -> dict:
    """Wait until the daemon has finished its fixture-library sync (items mapped)."""
    return _poll(
        lambda: (lambda st: st if (not st["syncing"] and st["last_full_sync"]) else None)(ipc("STATUS")),
        timeout=timeout,
    )


def _item_id(item: dict) -> str:
    """The Jellyfin item id embedded in a widget item's plugin_url."""
    query = parse_qs(urlsplit(item["plugin_url"]).query)
    return (query.get("id") or [""])[0]


def _cw_item(payload: list, item_id: str):
    """The Continue Watching entry for ``item_id``, or None."""
    for item in payload:
        if _item_id(item) == item_id:
            return item
    return None


def _stop_event(item_id: str, pos: float, duration: float) -> str:
    return (
        "EVENT "
        + json.dumps(
            {"event": "stopped", "item_id": item_id, "pos": pos, "duration": duration}
        )
    )


# The three server paths an in-flight stop can touch.  Faulting all of them
# suppresses the async publish, so the optimistic in-memory payload is what a
# stop-shared read observes (the point of Step 5's "no HTTP round-trip
# required" — see the disclosure in the test below).
STOP_PATHS = ("/Sessions/Playing/Stopped", "/UserItems/Resume", "/Shows/NextUp")


# ------------------------- Step 5: optimistic Continue Watching on stop


def test_optimistic_continue_watching_on_stop(fake_admin, ipc):
    ipc("PRIME_WIDGETS", timeout=90)
    primed = ipc("WIDGET continue_watching")
    assert _cw_item(primed, "jf-movie-1080") is not None, "in-progress movie must start in Continue Watching"

    # --- optimistic fast path, no HTTP round-trip required -------------------
    # Faulting the three stop paths suppresses every stop publish, which is
    # exactly the "no HTTP round-trip required" condition: the payload below is
    # served purely from the optimistic in-memory mutation.  A publish that does
    # land is covered by the stale-refresh regression test below, which asserts
    # the optimistic value survives it too.
    for path in STOP_PATHS:
        fake_admin.fault(path, status=503)
    seen = len(fake_admin.requests())
    try:
        ipc(_stop_event("jf-movie-1080", 30.0, 100.0))

        # Stop-shared read: allowed to block on the in-flight stop refresh.
        cw = ipc("WIDGET continue_watching")
        item = _cw_item(cw, "jf-movie-1080")
        assert item is not None, "the item must still be present"
        assert item["resume_pos"] == 30, item  # the optimistic resume_pos

        # No HTTP round-trip produced this payload: the stop report fired (the
        # window is the real stop path), but the fake still stores the pre-stop
        # position — so no fetch result could ever equal the optimistic value.
        new_paths = [request["path"] for request in fake_admin.requests()[seen:]]
        assert "/Sessions/Playing/Stopped" in new_paths, new_paths
        stored = next(
            item for item in fake_admin.state()["library"]["items"] if item["Id"] == "jf-movie-1080"
        )
        assert stored["UserData"]["PlaybackPositionTicks"] == 1234 * 10_000_000
        assert item["resume_pos"] != stored["UserData"]["PlaybackPositionTicks"] // 10_000_000
    finally:
        fake_admin.clear_faults()

    # --- the >= 90% removal rule, healthy path ------------------------------
    gen_before = ipc("STATUS")["widget_gen"]
    ipc(_stop_event("jf-movie-1080", 95.0, 100.0))

    cw = ipc("WIDGET continue_watching")
    assert _cw_item(cw, "jf-movie-1080") is None, "the item must be removed at >= 90%"

    after = _poll(
        lambda: (lambda st: st if st["widget_gen"] > gen_before else None)(ipc("STATUS")),
        timeout=10.0,
    )
    assert after["widget_gen"] > gen_before


# ---------------- Issue #23: a stale in-flight refresh must not win


def test_stop_shared_read_keeps_optimistic_resume_pos_over_a_stale_refresh(
    fake_admin, ipc
):
    """A pass that fetched before the stop must not revert the optimistic value.

    Regression for #23: the stop-shared read returned the stale server
    resume_pos when a pre-stop widget rebuild published after the optimistic
    in-memory update.
    """
    ipc("PRIME_WIDGETS", timeout=90)
    baseline = _cw_item(ipc("WIDGET continue_watching"), "jf-movie-1080")
    assert baseline is not None and baseline["resume_pos"] == 1234, baseline

    # Park a full pass after its resume/NextUp fetches, and disable the stop
    # fast path so only that pre-stop pass can republish Continue Watching.
    # The request log is written before faults are applied, so polling it is a
    # race-free synchronisation point.
    fake_admin.fault("/Shows/NextUp", gate=True)
    fake_admin.fault("/Sessions/Playing/Stopped", status=503)
    seen = len(fake_admin.requests())
    reply = {}

    def refresh():
        reply["widgets"] = ipc("REFRESH_WIDGETS", timeout=30)

    worker = threading.Thread(target=refresh, name="stale-refresh", daemon=True)
    try:
        worker.start()
        _poll(
            lambda: {r["path"] for r in fake_admin.requests()[seen:]}
            >= {"/UserItems/Resume", "/Shows/NextUp"},
            timeout=10.0,
        )

        ipc(_stop_event("jf-movie-1080", 30.0, 100.0))
        item = _cw_item(ipc("WIDGET continue_watching"), "jf-movie-1080")
        assert item is not None, "the item must still be present"
        assert item["resume_pos"] == 30, item

        # Release the parked pre-stop pass: its stale 1234 body is published now.
        gen_before = ipc("STATUS")["widget_gen"]
        fake_admin.clear_faults()
        worker.join(timeout=30)
        assert not worker.is_alive(), reply
        _poll(lambda: ipc("STATUS")["widget_gen"] > gen_before, timeout=10.0)

        item = _cw_item(ipc("WIDGET continue_watching"), "jf-movie-1080")
        assert item is not None, "the stale publish must not drop the item"
        assert item["resume_pos"] == 30, item
    finally:
        fake_admin.clear_faults()
        worker.join(timeout=5)


# ------------------------------- Step 6: stop gate ordering


def test_stop_gate_never_returns_a_torn_payload(fake_admin, ipc):
    ipc("PRIME_WIDGETS", timeout=90)

    # Slow the stop pipeline's item-detail fetch by 800 ms.
    fake_admin.fault("/Users/u1/Items/jf-movie-1080", delay_ms=800)
    try:
        started = time.monotonic()
        ipc(_stop_event("jf-movie-1080", 30.0, 100.0))
        cw = ipc("WIDGET continue_watching")  # stop-shared: waits on the gate
        elapsed = time.monotonic() - started

        # Inside the 20 s stop-shared window (no sub-second latency claim).
        assert elapsed < 20.0, f"stop-shared read took {elapsed:.1f}s"

        # Never torn: a complete snapshot with well-formed items.
        assert isinstance(cw, list), cw
        ids = [_item_id(item) for item in cw]
        assert len(ids) == len(set(ids)), ids
        assert set(ids) == {"jf-movie-1080", "jf-ep-b"}, ids
        sort_ts = [item["sort_ts"] for item in cw]
        assert sort_ts == sorted(sort_ts, reverse=True), sort_ts
        for item in cw:
            for field in ("title", "plugin_url", "is_folder", "is_playable", "art", "media_type", "sort_ts", "resume_pos"):
                assert field in item, item
    finally:
        fake_admin.clear_faults()


# --------------------------- Step 8: local SQLite write on stop


def test_local_sqlite_write_on_stop(fake_admin, kodi_home, ipc):
    _wait_synced(ipc)
    db = kodi_home.database / "MyVideos150.db"

    file_rows = rows(db, "SELECT idFile FROM files WHERE strFilename LIKE ?", ("%jf-movie-1080%",))
    assert file_rows, "the sync must have mapped jf-movie-1080 to a files row"
    file_id = file_rows[0][0]

    def bookmark_rows():
        return rows(
            db,
            "SELECT timeInSeconds, totalTimeInSeconds, type FROM bookmark WHERE idFile=? AND type=1",
            (file_id,),
        )

    def play_count():
        return scalar(db, "SELECT playCount FROM files WHERE idFile=?", (file_id,))

    play_before = play_count()

    # Disclosure (see task-7-report.md C-Stop): on a confirmed stop report the
    # daemon writes the server-echoed UserData (apply_item_userdata); the fake's
    # /Sessions/Playing/Stopped does not echo PositionTicks (real Jellyfin
    # does), so that echo is the stale pre-stop position.  Failing the stop
    # report exercises the daemon's local-authority path (apply_playback),
    # which is the path that writes "the reported position" — the brief's
    # literal assertion.
    fake_admin.fault("/Sessions/Playing/Stopped", status=503)
    try:
        # < 90%: a type-1 bookmark row with the reported position, no playCount
        # increment.  Landed by the async stop pipeline — poll with a deadline.
        ipc(_stop_event("jf-movie-1080", 30.0, 100.0))
        _poll(lambda: (30.0, 100.0, 1) in bookmark_rows(), timeout=10.0)
        assert bookmark_rows() == [(30.0, 100.0, 1)], bookmark_rows()
        assert play_count() == play_before, "no increment below 90%"

        # >= 90%: playCount increments and the resume bookmark is cleared.
        ipc(_stop_event("jf-movie-1080", 95.0, 100.0))
        _poll(lambda: (play_count() or 0) == (play_before or 0) + 1, timeout=10.0)
        assert (play_count() or 0) == (play_before or 0) + 1
        assert bookmark_rows() == [], bookmark_rows()
    finally:
        fake_admin.clear_faults()
