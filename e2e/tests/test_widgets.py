"""Task 7 — widget payloads and generation watermarks.

Drives the real jellykodi-rs daemon over IPC against the fake Jellyfin server
and asserts only observable behaviour: ``WIDGET`` payload shapes, the
``PRIME_WIDGETS``/``REFRESH_WIDGETS``/``RESYNC`` command surface, fault
tolerance of the widget refresh, and the ``library_gen``/``widget_gen``
watermarks.  This file covers brief Steps 1-4 and 7 of the task's 8-step
brief (Steps 5, 6 and 8 — the stop-path instant refresh — live in
``test_stop_refresh.py``).

One test function per brief step.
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

    def fault(self, path_needle: str, status: int | None = None, delay_ms: int | None = None,
              gate: bool = False):
        return self._json(
            "/__admin/fault",
            {"path_needle": path_needle, "status": status, "delay_ms": delay_ms, "gate": gate},
        )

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

ITEM_FIELDS = ("title", "plugin_url", "is_folder", "is_playable", "art", "media_type", "votes")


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


def test_movie_recommendations_use_recommendations_endpoint(ipc, fake_jellyfin):
    ipc("PRIME_WIDGETS", timeout=90)

    assert any(
        req["path"] == "/Movies/Recommendations" and req["query"].get("UserId") == "u1"
        for req in fake_jellyfin.requests
    ), "daemon must fetch movie recommendations for the current user"

    recs = ipc("WIDGET movie_recommendations")
    random_movies = ipc("WIDGET random_movies")
    rec_ids = [_item_id(item) for item in recs]

    assert rec_ids, "recommendations endpoint should populate the widget"
    assert len(rec_ids) == len(set(rec_ids)), f"duplicate recommendation ids: {rec_ids}"
    assert all(item["media_type"] == "movie" for item in recs)
    assert rec_ids != [_item_id(item) for item in random_movies]


# ------------------------------------------- Step 2: Continue Watching merge


def test_continue_watching_merges_resume_and_in_progress(fake_jellyfin, ipc):
    ipc("PRIME_WIDGETS", timeout=90)

    cw = ipc("WIDGET continue_watching")
    ids = [_item_id(item) for item in cw]

    # Both an in-progress movie and an in-progress episode are present.
    assert "jf-movie-1080" in ids, ids
    assert "jf-ep-b" in ids, ids
    by_id = dict(zip(ids, cw))
    assert by_id["jf-movie-1080"]["media_type"] == "movie"
    episode = by_id["jf-ep-b"]
    assert episode["media_type"] == "episode"
    base = fake_jellyfin.base_url
    assert episode["art"]["poster"] == (
        f"{base}/Items/jf-show-alt/Images/Primary?maxWidth=600&quality=90&tag=jf-img-show-p"
    )
    assert episode["art"]["fanart"] == (
        f"{base}/Items/jf-show/Images/Backdrop?maxWidth=1280&quality=90&tag=jf-img-show-b"
    )
    assert episode["art"]["landscape"] == (
        f"{base}/Items/jf-show/Images/Thumb?maxWidth=800&quality=90&tag=jf-img-show-t"
    )
    assert episode["art"]["clearlogo"] == (
        f"{base}/Items/jf-show/Images/Logo?maxWidth=800&quality=90&tag=jf-img-show-logo"
    )
    assert isinstance(episode["votes"], int)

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
    # The duplicate-RESYNC contract (already_pending/already_running) is pinned
    # deterministically in tests/ipc_commands.rs::resync_is_idempotent_while_pending;
    # gating a live HTTP fetch here raced with background widget refreshes.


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


def test_empty_widget_marks_directory_succeeded(repo_root, recorder):
    from e2e.harness.addon import load_addon_module

    addon_dir = repo_root / "plugin.video.jellykodi"
    default = load_addon_module("default", addon_dir, ["default.py"], recorder)
    default.HANDLE = 7
    default.render_items([], content="movies")

    assert recorder.end_of_directory, "expected endOfDirectory call"
    entry = recorder.end_of_directory[-1]
    assert entry["handle"] == 7
    assert entry["succeeded"] is True, entry

