"""Task 7 — widget payloads and generation watermarks.

Drives the real jellykodi-rs daemon over IPC against the fake Jellyfin server
and asserts only observable behaviour: ``WIDGET`` payload shapes, the
``PRIME_WIDGETS``/``REFRESH_WIDGETS``/``RESYNC`` command surface, fault
tolerance of the widget refresh, and the ``library_gen``/``widget_gen``
watermarks.  Brief Steps 1-4 and 7, plus the art-gating carry-over ruling.

One test function per brief step (the art-gating ruling is one extra test).
"""

from __future__ import annotations

import json
import time
import urllib.request
from urllib.parse import parse_qs, urlsplit

import pytest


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

    def mutate(self, op: str, **body):
        reply = self._json("/__admin/mutate", {"op": op, **body})
        assert reply.get("ok") is True, reply
        return reply

    def fault(self, path_needle: str, status: int | None = None, delay_ms: int | None = None):
        return self._json("/__admin/fault", {"path_needle": path_needle, "status": status, "delay_ms": delay_ms})

    def clear_faults(self):
        return self._json("/__admin/faults/clear", {})

    def requests(self) -> list:
        return self._json("/__admin/requests")["requests"]

    def push_ws(self, message: dict):
        return self._json("/__admin/ws", message)

    def reset(self):
        return self._json("/__admin/reset", {})


@pytest.fixture(autouse=True)
def _pristine_fake(fake_jellyfin):
    """Reset the shared session fake around every test in this module.

    The fake is session-scoped and shared across files; other files may leave
    mutations behind (e.g. test_smoke.py's PLAYED/FAVORITE round-trip), so this
    module always starts and ends from the pristine fixture."""
    admin = FakeAdmin(fake_jellyfin.base_url)
    admin.reset()
    yield
    admin.reset()


@pytest.fixture()
def fake_admin(fake_jellyfin):
    """Client for library mutations and faults.  The autouse ``_pristine_fake``
    fixture resets the shared fake before and after every test, so mutations
    never leak to other tests or later task files."""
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


# The daemon's full widget name/alias surface (brief Step 1).
WIDGET_KEYS = (
    "continue_watching",
    "resume",
    "next_up",
    "tv_next_up",
    "in_progress_movies",
    "movies_in_progress",
    "in_progress_episodes",
    "tv_in_progress",
    "recently_added_movies",
    "recently_added_episodes",
    "recent_movies",
    "recent_episodes",
    "favorites_movies",
    "favorites_shows",
    "favorites_all",
    "favorites",
    "favorite_collections",
    "recent_all",
    "random_movies",
    "movie_recommendations",
    "random_tvshows",
    "random_all",
    "unplayed_movies",
    "collections",
    "cast",
)

ITEM_FIELDS = ("title", "plugin_url", "is_folder", "is_playable", "art", "media_type")


# ------------------------------------------------------- Step 1: payload shape


def test_every_widget_key_returns_a_well_formed_array(ipc):
    ipc("PRIME_WIDGETS", timeout=90)

    non_empty = 0
    for key in WIDGET_KEYS:
        payload = ipc(f"WIDGET {key}")
        assert isinstance(payload, list), f"{key} must return a JSON list, got {payload!r}"
        if payload:
            non_empty += 1
        for item in payload:
            for field in ITEM_FIELDS:
                assert field in item, f"{key} item missing {field!r}: {item!r}"
            assert isinstance(item["title"], str)
            assert item["plugin_url"].startswith("plugin://plugin.video.jellykodi/")
            assert isinstance(item["is_folder"], bool)
            assert isinstance(item["is_playable"], bool)
            assert isinstance(item["art"], dict)
            assert isinstance(item["media_type"], str)

    assert non_empty >= 5, f"fixture library should populate several widgets, got {non_empty}"
    # An unknown key is an empty list, not an error.
    assert ipc("WIDGET no_such_widget") == []


# ------------------------------------------- Step 2: Continue Watching merge


def test_continue_watching_merges_resume_and_in_progress(ipc):
    ipc("PRIME_WIDGETS", timeout=90)

    cw = ipc("WIDGET continue_watching")
    ids = [_item_id(item) for item in cw]

    # Both an in-progress movie and an in-progress episode are present.
    assert "jf-movie-1080" in ids, ids
    assert "jf-ep-b" in ids, ids
    by_id = dict(zip(ids, cw))
    assert by_id["jf-movie-1080"]["media_type"] == "movie"
    assert by_id["jf-ep-b"]["media_type"] == "episode"

    # No duplicate ids across the returned list.
    assert len(ids) == len(set(ids)), ids

    # Sorted by sort_ts descending.
    sort_ts = [item["sort_ts"] for item in cw]
    assert sort_ts == sorted(sort_ts, reverse=True), sort_ts


# --------------------------------- Step 3: prime / refresh / resync commands


def test_prime_refresh_and_resync_commands(ipc):
    assert ipc("PRIME_WIDGETS", timeout=90) == {"ok": True}
    assert ipc("REFRESH_WIDGETS", timeout=90) == {"ok": True}

    first = ipc("RESYNC")
    assert first["queued"] is True
    assert set(first) == {"queued", "already_running", "already_pending"}

    second = ipc("RESYNC")
    assert second["already_pending"] is True or second["already_running"] is True, second


# ------------------------------------ Step 4: fault-tolerant widget refresh


@pytest.fixture()
def _nextup_fault_before_start(fake_jellyfin):
    """Break /Shows/NextUp *before* the daemon boots, so the startup widget
    refresh hits the fault (STATUS.last_error is recorded on that path)."""
    fake_jellyfin.set_fault("/Shows/NextUp", status=503)
    yield
    fake_jellyfin.clear_faults()


def test_widget_refresh_is_fault_tolerant(_nextup_fault_before_start, sidecar, ipc):
    # The startup refresh fails on NextUp, but the daemon keeps serving reads.
    status = _poll(lambda: (lambda st: st if st["last_error"] else None)(ipc("STATUS")), timeout=20.0)
    assert status["online"] is True

    payload = ipc("WIDGET next_up")
    assert isinstance(payload, list), payload


# ------------------------------- Step 7: generation watermarks + WS push


# Synthetic mid-test addition (public repo: jf- ids and invented names only).
NEW_MOVIE = {
    "Id": "jf-movie-new",
    "Type": "Movie",
    "MediaType": "Video",
    "Name": "JF Sample Movie New",
    "SortName": "JF Sample Movie New",
    "Overview": "Synthetic movie added mid-test through the admin mutate op.",
    "Path": "/jf-media/movies/jf-movie-new.mkv",
    "RunTimeTicks": 5400 * 10_000_000,
    "DateCreated": "2025-06-01T10:00:00.000Z",
    "UserData": {
        "Played": False,
        "PlayCount": 0,
        "PlaybackPositionTicks": 0,
        "LastPlayedDate": None,
        "IsFavorite": False,
    },
    "ImageTags": {"Primary": "jf-img-new-p"},
}


def test_generation_watermarks_and_ws_library_change(fake_admin, ipc):
    _wait_synced(ipc)
    before = ipc("STATUS")

    # RESYNC runs a full sync whose completion advances library_gen.
    resync = ipc("RESYNC")
    assert resync["queued"] is True
    after_resync = _poll(
        lambda: (lambda st: st if st["library_gen"] > before["library_gen"] else None)(ipc("STATUS")),
        timeout=30.0,
    )
    assert after_resync["library_gen"] > before["library_gen"]
    assert after_resync["widget_gen"] >= before["widget_gen"], "watermarks must never decrease"

    # LibraryChanged WS push + an added item: the rebuild publishes the item.
    fake_admin.mutate("add_item", item=NEW_MOVIE)
    fake_admin.push_ws({"MessageType": "LibraryChanged"})

    def new_movie_published():
        recent = ipc("WIDGET recently_added_movies")
        return recent if any(_item_id(item) == "jf-movie-new" for item in recent) else None

    _poll(new_movie_published, timeout=30.0)
    after_push = ipc("STATUS")

    assert after_push["library_gen"] >= after_resync["library_gen"], "watermarks must never decrease"
    assert after_push["widget_gen"] > after_resync["widget_gen"], "the rebuild must signal widget_gen"
    assert after_push["library_gen"] >= before["library_gen"]
    assert after_push["widget_gen"] >= before["widget_gen"]


# --------------------- carried ruling: per-key art gating on widget renders


FULL_TAG_MOVIE = {
    "Id": "jf-movie-full",
    "Type": "Movie",
    "MediaType": "Video",
    "Name": "JF Sample Movie Full Art",
    "SortName": "JF Sample Movie Full Art",
    "Overview": "Synthetic movie with the complete image-tag set.",
    "Path": "/jf-media/movies/jf-movie-full.mkv",
    "RunTimeTicks": 5400 * 10_000_000,
    "DateCreated": "2025-06-02T10:00:00.000Z",
    "UserData": {
        "Played": False,
        "PlayCount": 0,
        "PlaybackPositionTicks": 0,
        "LastPlayedDate": None,
        "IsFavorite": False,
    },
    "ImageTags": {"Primary": "jf-img-full-p", "Thumb": "jf-img-full-t", "Logo": "jf-img-full-l"},
    "BackdropImageTags": ["jf-img-full-b"],
}


def _art_by_id(recorder) -> dict:
    """Map rendered directory items to their setArt dicts, keyed by item id."""
    arts = {}
    for url, listitem, _is_folder in recorder.directory_items:
        query = parse_qs(urlsplit(url).query)
        item_id = (query.get("id") or [""])[0]
        if item_id:
            arts[item_id] = dict(listitem.art)
    return arts


@pytest.mark.xfail(
    strict=True,
    reason=(
        "plan-text conflict, escalated in task-7-report.md (C-Art): the ruling expects "
        "ImageTags-gated setArt keys in the widget render path, but render_items passes the "
        "daemon's unconditional KodiArt (poster/fanart/thumb built from the item id, no "
        "clearlogo key, no ImageTags gating)"
    ),
)
def test_widget_render_art_is_gated_per_image_tags(fake_admin, sidecar, ipc, recorder, run_plugin):
    sidecar.send("PRIME_WIDGETS", timeout=90)
    fake_admin.mutate("add_item", item=FULL_TAG_MOVIE)
    sidecar.send("REFRESH_WIDGETS", timeout=90)

    # Case A — an item whose ImageTags lack Backdrop/Thumb renders setArt
    # without those keys (or empty): jf-ep-b carries no ImageTags at all.
    run_plugin({"mode": "widget", "type": "continue_watching"})
    arts = _art_by_id(recorder)
    assert "jf-ep-b" in arts, arts.keys()
    assert "fanart" not in arts["jf-ep-b"] or not arts["jf-ep-b"]["fanart"], arts["jf-ep-b"]
    assert "thumb" not in arts["jf-ep-b"] or not arts["jf-ep-b"]["thumb"], arts["jf-ep-b"]

    # Case B — an item WITH full tags renders poster/fanart/clearlogo etc.:
    # jf-movie-full carries Primary+Thumb+Logo and a Backdrop tag.
    run_plugin({"mode": "widget", "type": "recently_added_movies"})
    arts = _art_by_id(recorder)
    assert "jf-movie-full" in arts, arts.keys()
    assert "poster" in arts["jf-movie-full"], arts["jf-movie-full"]
    assert "fanart" in arts["jf-movie-full"], arts["jf-movie-full"]
    assert "clearlogo" in arts["jf-movie-full"], arts["jf-movie-full"]

    # Case C — a PARTIAL-tag case (only Primary) renders only that key:
    # jf-movie-1080 carries ImageTags.Primary and nothing else.
    assert "jf-movie-1080" in arts, arts.keys()
    assert set(arts["jf-movie-1080"]) == {"poster"}, arts["jf-movie-1080"]
