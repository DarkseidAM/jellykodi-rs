"""Task 9 — delta sync, KodiSyncQueue, and WebSocket events (task-9-brief.md).

One test function per brief step (Steps 1-9).  Each test drives the REAL
jellykodi-rs daemon against the stateful fake Jellyfin and asserts the delta
plane: KodiSyncQueue consume-once deltas (played state, removals, additions),
the ``/getItems`` lowercase route fallback, the 404-deletes-mapping
reconciliation, ``sibling_map`` reconciliation for the merged-version episode,
and the WebSocket contract (KeepAlive, push-driven delta fetch, reconnect
after a dropped socket).

Delivery semantics this module leans on (src/sync/mod.rs ``run_sync_workers``
+ the fake's consume-once ``kodisync_items``):

* Steps 1, 6, 7 push ``UserDataChanged`` over the fake's WebSocket so
  ``delta_notify`` fetches the delta immediately; Steps 2/3 deliberately do
  NOT push — the 1 s ``kodisync_poll_secs`` poll delivers those deltas.  Both
  delivery paths are covered.
* Step 4 boots a daemon with ``kodisync_poll_secs=60`` so a ``getItems``
  request landing within ~2 s of the ``LibraryChanged`` push cannot be the
  poll tick — that is the brief's "without waiting for the poll interval"
  made measurable.  Latency is measured from the push.
* Step 8's sibling-keyed played toggle rides the harness's playback-stop
  ``EVENT`` — the trigger Task 8's probe proved end to end (task-8-report.md
  SUPP-2): the fake's ``set_played`` rejects the source id (400 — it is a
  MediaSource Id, not an item) and a KodiSyncQueue entry keyed by the source
  id would drive the daemon's missing-item path instead of the ``resolve_file_id``
  ``lookup_sibling`` fallback.  The reconcile delta runs BEFORE the toggle
  because a primary-keyed delta applies the primary's fetched userdata
  (``apply_item_userdata`` writes NULL playCount for unplayed), which would
  overwrite a previously toggled played state.

Fault needles match path substrings case-sensitively: ``/GetItems`` never
matches the lowercase ``/getItems`` route.  All waits are polls with
deadlines; the shared session fake is restored via ``POST /__admin/reset`` +
``/__admin/faults/clear`` in fixture teardown.
"""

from __future__ import annotations

import json
import time
import urllib.request

import pytest

from e2e.harness.kodi_db import rows, scalar
from e2e.harness.sidecar import build_sidecar

TICKS_SECOND = 10_000_000

# A complete synthetic movie for Step 3's add_item delta (the same shape the
# fixture movies carry: art via ImageTags, ids via ProviderIds, one source).
DELTA_MOVIE = {
    "Id": "jf-movie-delta",
    "Type": "Movie",
    "MediaType": "Video",
    "Name": "JF Delta Movie",
    "SortName": "JF Delta Movie",
    "Overview": "Synthetic movie added through a KodiSyncQueue delta.",
    "Path": "/jf-media/movies/jf-movie-delta.mkv",
    "RunTimeTicks": 5_400 * TICKS_SECOND,
    "ProductionYear": 2026,
    "PremiereDate": "2026-01-01T00:00:00.000Z",
    "DateCreated": "2026-01-02T09:00:00.000Z",
    "OfficialRating": "PG",
    "CommunityRating": 7.0,
    "Genres": ["Drama"],
    "Studios": [{"Name": "JF Synthetic Studios"}],
    "ProviderIds": {"Imdb": "tt0000042"},
    "UserData": {
        "Played": False,
        "PlayCount": 0,
        "PlaybackPositionTicks": 0,
        "LastPlayedDate": None,
        "IsFavorite": False,
    },
    "ImageTags": {"Primary": "jf-img-delta-p", "Thumb": "jf-img-delta-t"},
    "MediaSourceCount": 1,
    "MediaSources": [
        {
            "Id": "jf-ms-movie-delta",
            "Name": "1080p AVC AAC",
            "Path": "/jf-media/jf-movie-delta/jf-ms-movie-delta.mkv",
            "Container": "mkv",
            "Size": 3_000_000_000,
            "Bitrate": 8_000_000,
            "RunTimeTicks": 5_400 * TICKS_SECOND,
            "SupportsDirectPlay": True,
            "SupportsDirectStream": True,
            "SupportsTranscoding": True,
            "DirectStreamUrl": "/Videos/jf-movie-delta/stream",
            "TranscodingUrl": None,
            "MediaStreams": [
                {
                    "Type": "Video",
                    "Index": 0,
                    "Codec": "h264",
                    "Width": 1920,
                    "Height": 1080,
                    "AspectRatio": "16:9",
                    "VideoRangeType": "SDR",
                    "IsExternal": False,
                    "IsTextSubtitleStream": False,
                    "SupportsExternalStream": False,
                },
                {
                    "Type": "Audio",
                    "Index": 1,
                    "Codec": "aac",
                    "Channels": 2,
                    "Language": "eng",
                    "IsExternal": False,
                    "IsTextSubtitleStream": False,
                    "SupportsExternalStream": False,
                },
            ],
            "MediaAttachments": [],
        }
    ],
}


# --------------------------------------------------------------------------- #
# Fake control plane + polling helpers (deadlines, no bare sleeps)             #
# --------------------------------------------------------------------------- #


class FakeAdmin:
    """Thin client for the fake Jellyfin /__admin control plane (Task 9)."""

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

    def clear_faults(self):
        return self._post("/__admin/faults/clear", {})

    def fault(self, path_needle: str, status: int | None = None, delay_ms: int | None = None):
        return self._post(
            "/__admin/fault",
            {"path_needle": path_needle, "status": status, "delay_ms": delay_ms},
        )

    def mutate(self, op: str, **fields):
        return self._post("/__admin/mutate", {"op": op, **fields})

    def requests(self) -> list:
        return self._get("/__admin/requests")["requests"]

    def state(self) -> dict:
        return self._get("/__admin/state")

    def ws_close(self):
        return self._post("/__admin/ws/close", {})


@pytest.fixture(autouse=True)
def _pristine_fake(fake_jellyfin):
    """Reset the shared session fake around every test in this module.

    The fake is session-scoped and shared across files; these tests mutate it
    (playback state, faults, WS traffic), so each test starts and ends from
    the pristine fixture via the admin plane."""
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


def _poll(check, *, timeout=30.0, interval=0.1, what="condition"):
    """Poll ``check`` until it returns a truthy value; fail on deadline."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(interval)
    raise AssertionError(f"timed out after {timeout:.1f}s waiting for {what}")


def wait_full_synced(send, *, timeout=60.0):
    """Wait for a completed full sync: `syncing` false and `last_full_sync` set."""
    return _poll(
        lambda: (lambda s: s if (not s["syncing"] and s["last_full_sync"]) else None)(send("STATUS")),
        timeout=timeout,
        what="full sync completion (syncing==false && last_full_sync)",
    )


def live_db(kodi_home):
    return kodi_home.database / "MyVideos150.db"


def map_db(kodi_home):
    return kodi_home.profile / "jellykodi_map.db"


def _play_count(db, file_id):
    return scalar(db, "SELECT playCount FROM files WHERE idFile=?", (file_id,))


def _bookmark_rows(db, file_id):
    return rows(
        db,
        "SELECT timeInSeconds, totalTimeInSeconds, type FROM bookmark WHERE idFile=?",
        (file_id,),
    )


def _stop_event(item_id: str, pos: float, duration: float) -> str:
    return "EVENT " + json.dumps(
        {"event": "stopped", "item_id": item_id, "pos": pos, "duration": duration}
    )


# --------------------------------------------------------------------------- #
# Step 1: delta applies played state                                           #
# --------------------------------------------------------------------------- #


def test_delta_applies_played_state_and_clears_bookmarks(kodi_home, sidecar, ipc, fake_admin, fake_jellyfin):
    wait_full_synced(ipc)
    db = live_db(kodi_home)
    file_ids = rows(db, "SELECT idFile FROM files WHERE strFilename LIKE ?", ("%jf-movie-1080%",))
    assert len(file_ids) == 1, file_ids
    file_id = file_ids[0][0]

    # Full sync seeds the resume bookmark from the fixture's in-progress
    # UserData (1234 s of 5400 s) and leaves playCount NULL (unplayed).
    assert _bookmark_rows(db, file_id) == [(1234.0, 5400.0, 1)]
    assert _play_count(db, file_id) is None

    fake_admin.mutate("set_played", id="jf-movie-1080", played=True)
    fake_jellyfin.push_ws({"MessageType": "UserDataChanged"})

    _poll(
        lambda: (_play_count(db, file_id) or 0) == 1,
        timeout=15.0,
        what="delta-applied playCount for jf-movie-1080",
    )
    assert (_play_count(db, file_id) or 0) == 1  # incremented: NULL -> 1
    assert _bookmark_rows(db, file_id) == [], "set_played must clear the file's bookmarks"


# --------------------------------------------------------------------------- #
# Step 2: delta removes deleted items                                          #
# --------------------------------------------------------------------------- #


def test_delta_removes_deleted_items(kodi_home, sidecar, ipc, fake_admin):
    wait_full_synced(ipc)
    db, mdb = live_db(kodi_home), map_db(kodi_home)
    assert scalar(db, "SELECT COUNT(*) FROM movie WHERE c00='JF Sample Movie 2160'") == 1
    assert scalar(mdb, "SELECT COUNT(*) FROM map WHERE jellyfin_id='jf-movie-2160'") == 1

    # No WS push on purpose: the 1 s KodiSyncQueue poll delivers this removal
    # (consume-once delta), covering the poll-driven delivery path.
    fake_admin.mutate("remove_item", id="jf-movie-2160")

    _poll(
        lambda: scalar(mdb, "SELECT COUNT(*) FROM map WHERE jellyfin_id='jf-movie-2160'") == 0,
        timeout=15.0,
        what="delete_mapped of jf-movie-2160 (map row removed)",
    )
    assert scalar(db, "SELECT COUNT(*) FROM movie WHERE c00='JF Sample Movie 2160'") == 0
    assert scalar(mdb, "SELECT COUNT(*) FROM map WHERE jellyfin_id='jf-movie-2160'") == 0


# --------------------------------------------------------------------------- #
# Step 3: delta adds new items                                                 #
# --------------------------------------------------------------------------- #


def test_delta_adds_new_items_with_art_and_uniqueid(kodi_home, sidecar, ipc, fake_admin):
    wait_full_synced(ipc)
    db, mdb = live_db(kodi_home), map_db(kodi_home)

    # Poll-delivered like Step 2 (no push): the delta inserts the new movie.
    fake_admin.mutate("add_item", item=DELTA_MOVIE)

    # The mapping row is the completion barrier: the Kodi row is written before
    # MapDb::upsert_rows, so polling the movie row alone can observe a
    # half-finished insertion (the deletion tests also gate on the mapping).
    _poll(
        lambda: scalar(mdb, "SELECT COUNT(*) FROM map WHERE jellyfin_id='jf-movie-delta'") == 1,
        timeout=15.0,
        what="delta-inserted mapping for jf-movie-delta",
    )
    movie_id = scalar(db, "SELECT idMovie FROM movie WHERE c00='JF Delta Movie'")
    assert scalar(mdb, "SELECT COUNT(*) FROM map WHERE jellyfin_id='jf-movie-delta'") == 1

    # Art from ImageTags (Primary -> poster, Thumb -> landscape), non-empty URLs.
    art = dict(rows(db, "SELECT type, url FROM art WHERE media_type='movie' AND media_id=?", (movie_id,)))
    assert art.get("poster"), art
    assert art.get("landscape"), art

    # uniqueid from ProviderIds (one row per provider id).
    assert rows(
        db,
        "SELECT type, value FROM uniqueid WHERE media_type='movie' AND media_id=?",
        (movie_id,),
    ) == [("imdb", "tt0000042")]


# --------------------------------------------------------------------------- #
# Step 4: LibraryChanged triggers a delta (push latency, not the poll tick)    #
# --------------------------------------------------------------------------- #


def test_library_changed_push_triggers_delta_fetch_fast(repo_root, kodi_home, fake_jellyfin, fake_admin):
    # The poll interval is deliberately 60 s for this daemon so a getItems
    # request landing within ~2 s of the push CANNOT be the poll tick: this
    # proves LibraryChanged drives the delta fetch by itself, exactly the
    # brief's "without waiting for the poll interval".  The latency below is
    # measured from the push (the fresh map db means the startup path never
    # calls getItems, so the first hit is this push's fetch).
    sc = build_sidecar(repo_root, kodi_home, fake_jellyfin.base_url, kodisync_poll_secs=60)
    try:
        sc.wait_ready()
        wait_full_synced(sc.send)
        seen = len(fake_admin.requests())

        pushed_at = time.monotonic()
        fake_jellyfin.push_ws({"MessageType": "LibraryChanged"})

        def getitems_since():
            return [
                r
                for r in fake_admin.requests()[seen:]
                if r["path"].endswith("/GetItems") or r["path"].endswith("/getItems")
            ]

        deadline = pushed_at + 2.0
        latency = None
        while time.monotonic() < deadline:
            hits = getitems_since()
            if hits:
                latency = time.monotonic() - pushed_at
                break
            time.sleep(0.02)
        assert latency is not None, (
            "LibraryChanged must fetch the KodiSyncQueue delta within ~2 s of the "
            "push (poll interval here is 60 s, so the poll tick cannot explain it)"
        )
        assert latency < 2.0, f"delta fetch latency after push: {latency:.3f}s"
    finally:
        sc.stop()


# --------------------------------------------------------------------------- #
# Step 5: WebSocket keep-alive                                                 #
# --------------------------------------------------------------------------- #


def test_websocket_keepalive_reply_and_online(fake_jellyfin, sidecar, ipc):
    # The fake sends ForceKeepAlive as the first frame of every /socket connect
    # and records client->server traffic in ws_messages; the sidecar must
    # answer with a KeepAlive JSON message (src/jellyfin/ws.rs handle_text).
    # Any recorded KeepAlive is structurally after the fake's ForceKeepAlive.
    assert ipc("STATUS")["online"] is True

    _poll(
        lambda: any(m == {"MessageType": "KeepAlive"} for m in fake_jellyfin.ws_messages),
        timeout=10.0,
        what="KeepAlive reply recorded by the fake",
    )

    # online stays true across the observation window and the socket stays up.
    assert ipc("STATUS")["online"] is True
    assert fake_jellyfin.ws_client_count == 1


# --------------------------------------------------------------------------- #
# Step 6: lowercase getItems fallback                                          #
# --------------------------------------------------------------------------- #


def test_lowercase_getitems_fallback_still_applies_delta(kodi_home, sidecar, ipc, fake_admin, fake_jellyfin):
    wait_full_synced(ipc)
    db = live_db(kodi_home)
    file_ids = rows(db, "SELECT idFile FROM files WHERE strFilename LIKE ?", ("%jf-movie-1080%",))
    assert len(file_ids) == 1, file_ids
    file_id = file_ids[0][0]
    assert _play_count(db, file_id) is None

    # 404 the camelCase route only: fault needles match path substrings
    # case-sensitively, so "/Jellyfin.Plugin.KodiSyncQueue/u1/GetItems" can
    # never match the lowercase /getItems route the client falls back to.
    fake_admin.fault("/Jellyfin.Plugin.KodiSyncQueue/u1/GetItems", status=404)
    try:
        seen = len(fake_admin.requests())
        fake_admin.mutate("set_played", id="jf-movie-1080", played=True)
        fake_jellyfin.push_ws({"MessageType": "UserDataChanged"})

        _poll(
            lambda: (_play_count(db, file_id) or 0) == 1,
            timeout=15.0,
            what="delta applied through the lowercase getItems fallback",
        )
        assert (_play_count(db, file_id) or 0) == 1

        paths = [r["path"] for r in fake_admin.requests()[seen:]]
        assert "/Jellyfin.Plugin.KodiSyncQueue/u1/GetItems" in paths, paths
        assert "/Jellyfin.Plugin.KodiSyncQueue/u1/getItems" in paths, paths
    finally:
        fake_admin.clear_faults()


# --------------------------------------------------------------------------- #
# Step 7: delta 404 on get_item deletes the mapping                            #
# --------------------------------------------------------------------------- #


def test_delta_404_on_get_item_deletes_mapping_without_error(kodi_home, sidecar, ipc, fake_admin, fake_jellyfin):
    wait_full_synced(ipc)
    db, mdb = live_db(kodi_home), map_db(kodi_home)
    map_rows = rows(mdb, "SELECT kind, kodi_id, file_id FROM map WHERE jellyfin_id='jf-ep-a'")
    assert len(map_rows) == 1, map_rows
    kind, kodi_id, file_id = map_rows[0]
    assert kind == "episode"
    assert scalar(db, "SELECT COUNT(*) FROM episode WHERE idEpisode=?", (kodi_id,)) == 1

    # Serve the delta entry but 404 its GET /Users/u1/Items/{id} detail fetch:
    # the daemon must reconcile as "item deleted", not error the sync.
    fake_admin.fault("/Users/u1/Items/jf-ep-a", status=404)
    try:
        fake_admin.mutate("touch_last_update", id="jf-ep-a")
        fake_jellyfin.push_ws({"MessageType": "UserDataChanged"})

        _poll(
            lambda: scalar(mdb, "SELECT COUNT(*) FROM map WHERE jellyfin_id='jf-ep-a'") == 0,
            timeout=15.0,
            what="delete_mapped of jf-ep-a after the 404 detail fetch",
        )
        # The mapped row is removed rather than the sync erroring: live row and
        # file go with it and STATUS.last_error stays clean.
        assert scalar(db, "SELECT COUNT(*) FROM episode WHERE idEpisode=?", (kodi_id,)) == 0
        assert scalar(db, "SELECT COUNT(*) FROM files WHERE idFile=?", (file_id,)) == 0
        assert ipc("STATUS")["last_error"] is None
    finally:
        fake_admin.clear_faults()


# --------------------------------------------------------------------------- #
# Step 8: sibling reconciliation                                               #
# --------------------------------------------------------------------------- #


def test_sibling_reconciliation_and_sibling_keyed_played_state(kodi_home, sidecar, ipc, fake_admin, fake_jellyfin):
    wait_full_synced(ipc)
    db, mdb = live_db(kodi_home), map_db(kodi_home)

    # Model A (task-8-report.md): jf-ep-sib-alt is the second MediaSource Id
    # of jf-ep-sib, recorded as a sibling_map alias of the primary at full
    # sync by schema.rs item_sibling_pairs.
    expected_sibs = {("jf-ms-jf-ep-sib", "jf-ep-sib"), ("jf-ep-sib-alt", "jf-ep-sib")}
    sib_rows = rows(mdb, "SELECT sibling_id, primary_id FROM sibling_map WHERE primary_id='jf-ep-sib'")
    assert set(sib_rows) == expected_sibs, sib_rows

    map_rows = rows(mdb, "SELECT kind, kodi_id, file_id FROM map WHERE jellyfin_id='jf-ep-sib'")
    assert len(map_rows) == 1, map_rows
    kind, kodi_id, file_id = map_rows[0]
    assert kind == "episode"
    assert _play_count(db, file_id) is None
    # The alternate version's own file row (a kept videoversion of the same
    # episode) — the sibling-keyed update must NOT land here.
    alt_files = rows(db, "SELECT idFile FROM files WHERE strFilename LIKE ?", ("%source=jf-ep-sib-alt",))
    assert len(alt_files) == 1, alt_files
    alt_file = alt_files[0][0]
    assert alt_file != file_id
    alt_play_before = _play_count(db, alt_file)

    # (a) delta-time reconcile_siblings: a metadata touch on the primary runs
    # refresh_item_versions -> reconcile_siblings, which re-derives the alias
    # set from the item's MediaSources and must leave the pair intact.
    gen_before = ipc("STATUS")["library_gen"]
    seen = len(fake_admin.requests())
    fake_admin.mutate("touch_last_update", id="jf-ep-sib")
    fake_jellyfin.push_ws({"MessageType": "UserDataChanged"})
    # The batch bumps library_gen when apply_kodisync completes, so this wait
    # orders the reconcile before the sibling-keyed toggle below.
    _poll(
        lambda: ipc("STATUS")["library_gen"] > gen_before,
        timeout=15.0,
        what="applied delta batch for the jf-ep-sib metadata touch",
    )
    assert any(r["path"] == "/Users/u1/Items/jf-ep-sib" for r in fake_admin.requests()[seen:]), \
        "the delta must fetch the primary's detail (reconcile_siblings input)"
    sib_rows = rows(mdb, "SELECT sibling_id, primary_id FROM sibling_map WHERE primary_id='jf-ep-sib'")
    assert set(sib_rows) == expected_sibs, "sibling_map must reconcile to the source alias set"

    # (b) the sibling-keyed played toggle.  set_played rejects the source id
    # (400: not an item), so the toggle rides the playback-stop EVENT — the
    # trigger Task 8's probe proved (SUPP-2): the stop pipeline fetches
    # /Users/u1/Items/jf-ep-sib-alt (404 under Model A) and falls through to
    # apply_playback_without_increment -> resolve_file_id -> lookup_sibling
    # ("jf-ep-sib-alt" -> "jf-ep-sib"), writing the PRIMARY's file.
    ipc(_stop_event("jf-ep-sib-alt", 95.0, 100.0))
    _poll(
        lambda: (_play_count(db, file_id) or 0) == 1,
        timeout=15.0,
        what="primary file playCount reflecting the sibling-keyed played state",
    )

    # The three brief effects, end state:
    #   1. sibling_map reconciles (pair re-asserted and stable through the delta).
    sib_rows = rows(mdb, "SELECT sibling_id, primary_id FROM sibling_map WHERE primary_id='jf-ep-sib'")
    assert set(sib_rows) == expected_sibs, sib_rows
    #   2. the primary file's playCount reflects the sibling state, written via
    #      the resolve_file_id lookup_sibling fallback — the alternate version
    #      file is untouched by the sibling-keyed update.
    assert (_play_count(db, file_id) or 0) == 1
    assert _play_count(db, alt_file) == alt_play_before
    #   3. the mapping stays intact (no map row was created for the source id).
    assert rows(mdb, "SELECT kind, kodi_id, file_id FROM map WHERE jellyfin_id='jf-ep-sib'") == [
        (kind, kodi_id, file_id)
    ]
    assert scalar(mdb, "SELECT COUNT(*) FROM map WHERE jellyfin_id='jf-ep-sib-alt'") == 0


# --------------------------------------------------------------------------- #
# Step 9: reconnect after a dropped socket                                     #
# --------------------------------------------------------------------------- #


def test_ws_reconnect_after_dropped_socket(fake_jellyfin, sidecar, ipc, fake_admin):
    wait_full_synced(ipc)
    assert ipc("STATUS")["online"] is True

    def socket_requests():
        return [r for r in fake_admin.requests() if r["path"] == "/socket"]

    baseline = len(socket_requests())
    assert baseline >= 1, "the daemon must have completed its /socket handshake"

    # Force-close from the fake: POST /__admin/ws/close drops the transport
    # with no WebSocket CLOSE frame (a lost socket), which is the sidecar's
    # reconnect path (backoff starts at ws_reconnect_initial_ms=200).
    result = fake_admin.ws_close()
    assert result["closed"] == 1, result

    # Reconnect evidence: a new /socket request within a few seconds (the
    # request log, not a tight millisecond bound).
    _poll(
        lambda: len(socket_requests()) > baseline,
        timeout=5.0,
        interval=0.05,
        what="reconnect /socket request after the dropped socket",
    )

    # STATUS.online returns to true after the reconnect.
    status = _poll(
        lambda: (lambda s: s if s["online"] else None)(ipc("STATUS")),
        timeout=5.0,
        what="STATUS.online back to true after reconnect",
    )
    assert status["online"] is True
    assert fake_admin.state()["ws_clients"] == 1


def test_ws_reconnect_triggers_catchup_delta(repo_root, kodi_home, fake_jellyfin, fake_admin):
    sc = build_sidecar(repo_root, kodi_home, fake_jellyfin.base_url, kodisync_poll_secs=60)
    try:
        sc.wait_ready()
        wait_full_synced(sc.send)
        _poll(lambda: fake_admin.state()["ws_clients"] == 1, timeout=10.0, what="initial ws connection")

        db = live_db(kodi_home)
        file_ids = rows(db, "SELECT idFile FROM files WHERE strFilename LIKE ?", ("%jf-movie-1080%",))
        assert len(file_ids) == 1, file_ids
        file_id = file_ids[0][0]
        assert _play_count(db, file_id) is None

        # Keep /socket failing so the mutation is guaranteed to happen while disconnected.
        fake_admin.fault("/socket", status=503)
        result = fake_admin.ws_close()
        assert result["closed"] == 1, result

        _poll(
            lambda: fake_admin.state()["ws_clients"] == 0 and sc.send("STATUS")["online"] is False,
            timeout=10.0,
            interval=0.05,
            what="daemon disconnected and marked offline",
        )

        # Mutate without pushing a WS event while the socket is down.
        fake_admin.mutate("set_played", id="jf-movie-1080", played=True)

        # Allow reconnect; catch-up delta must run well before kodisync_poll_secs=60.
        fake_admin.clear_faults()
        _poll(
            lambda: fake_admin.state()["ws_clients"] == 1 and sc.send("STATUS")["online"] is True,
            timeout=10.0,
            interval=0.05,
            what="ws reconnect after clearing 503 fault",
        )
        _poll(
            lambda: (_play_count(db, file_id) or 0) == 1,
            timeout=10.0,
            interval=0.05,
            what="catch-up delta applied playCount after ws reconnect",
        )
        assert (_play_count(db, file_id) or 0) == 1
    finally:
        fake_admin.clear_faults()
        sc.stop()


def test_delta_updates_existing_movie_title_and_plot(kodi_home, sidecar, ipc, fake_admin, fake_jellyfin):
    wait_full_synced(ipc)
    db = live_db(kodi_home)
    last_full_before = ipc("STATUS")["last_full_sync"]
    movie_id = scalar(db, "SELECT idMovie FROM movie WHERE c00='JF Sample Movie 1080'")
    assert movie_id is not None

    item = fake_jellyfin.library._items["jf-movie-1080"]
    item["Name"] = "JF Updated Movie 1080"
    item["Overview"] = "Updated plot delivered via delta without full resync."
    fake_admin.mutate("touch_last_update", id="jf-movie-1080")
    fake_jellyfin.push_ws({"MessageType": "LibraryChanged"})

    _poll(
        lambda: scalar(db, "SELECT c00 FROM movie WHERE idMovie=?", (movie_id,)) == "JF Updated Movie 1080",
        timeout=15.0,
        what="delta-updated movie.c00 for jf-movie-1080",
    )
    assert scalar(db, "SELECT c01 FROM movie WHERE idMovie=?", (movie_id,)) == (
        "Updated plot delivered via delta without full resync."
    )
    assert ipc("STATUS")["last_full_sync"] == last_full_before
