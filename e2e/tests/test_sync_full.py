"""Task 8 — full sync, staging swap, and DB assertions (task-8-brief.md).

One test function per brief step (Steps 1-8).  Each test drives the REAL
jellykodi-rs daemon against the stateful fake Jellyfin and asserts on the Kodi
``MyVideos150.db`` written by the staging swap plus the ``jellykodi_map.db``
side database.

Mapped-content derivation (Steps 1/5/6/8 all lean on it).  The daemon's full
sync maps the fixture's content items as follows (``src/sync/schema.rs``
table writers + ``src/sync/mod.rs`` passes):

* movies: ``jf-movie-1080``, ``jf-movie-2160``, ``jf-movie-multi`` -> 3 rows
  (kind ``movie``).  ``jf-movie-multi`` is ONE movie with two MediaSources —
  not two items — so it has no ``movieversion`` map row (only
  ``PrimaryVersionId`` movie alternates get those).
* series: ``jf-show`` -> 1 row (kind ``tvshow``).
* seasons: ``jf-s0``, ``jf-s1`` -> 2 rows (kind ``season``).
* episodes: ``jf-ep-intro``, ``jf-ep-missing``, ``jf-ep-unaired``,
  ``jf-ep-a``, ``jf-ep-b``, ``jf-ep-sib`` -> 6 rows (kind ``episode``).
  ``jf-ep-sib`` is a merged two-version episode: the sibling id
  ``jf-ep-sib-alt`` is its second MediaSource Id (the alternate version; the
  fixture models no separate twin item — see e2e/fixtures/library.py), so it
  never maps as its own item.  The missing/unaired probes ARE mapped:
  ``items_page`` does not filter ``IsMissing``/``IsVirtualUnaired``.
* boxset: ``jf-boxset`` -> 1 row (kind ``set``).

Total = 13 mapped content items (== ``STATUS.library_items`` == the ``map``
row count == ``meta.last_count``).  Person items are never fetched
(``ExcludeItemTypes=Person,Studio,Genre,LiveTvChannel``) and never mapped.

All waits are polls with deadlines — the sync is small (``sync_page_size=25``)
but asynchronous end to end.
"""

from __future__ import annotations

import json
import pathlib
import sqlite3
import time
import urllib.request

import pytest

from e2e.harness.kodi_db import rows, scalar
from e2e.harness.sidecar import build_sidecar

# Mapped content dropped by the Step 6 shrink; what survives is the three
# movies + the boxset (4 mapped items, far below 50% of the prior 13).
SHRINK_DROP = (
    "jf-show",
    "jf-s0",
    "jf-s1",
    "jf-ep-intro",
    "jf-ep-missing",
    "jf-ep-unaired",
    "jf-ep-a",
    "jf-ep-b",
    "jf-ep-sib",
)

TABLES = (
    "movie",
    "tvshow",
    "seasons",
    "episode",
    "sets",
    "files",
    "art",
    "uniqueid",
    "rating",
    "actor_link",
    "genre_link",
    "studio_link",
    "streamdetails",
    "videoversion",
    "videoversiontype",
    "path",
    "tvshowlinkpath",
    "bookmark",
)


# --------------------------------------------------------------------------- #
# Polling / fake-control helpers (deadlines, no bare sleeps)                   #
# --------------------------------------------------------------------------- #

def wait_status(send, predicate, *, timeout=60.0, what="condition"):
    """Poll STATUS until `predicate(status)` holds; fail with the last reply."""
    deadline = time.monotonic() + timeout
    status = None
    while time.monotonic() < deadline:
        status = send("STATUS")
        if predicate(status):
            return status
        time.sleep(0.1)
    raise AssertionError(f"timed out after {timeout:.0f}s waiting for {what}; last STATUS={status}")


def wait_full_synced(send, *, timeout=60.0):
    """Wait for a completed full sync: `syncing` false and `last_full_sync` set."""
    return wait_status(
        send,
        lambda s: not s["syncing"] and s["last_full_sync"],
        timeout=timeout,
        what="full sync completion (syncing==false && last_full_sync)",
    )


def admin_post(base_url, path, payload=None):
    """Drive the fake's admin control plane (loop-thread serialized, no auth)."""
    req = urllib.request.Request(
        base_url + path,
        data=json.dumps(payload or {}).encode("utf-8"),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=10) as resp:
        return json.loads(resp.read())


def table_counts(db_path, tables=TABLES):
    return {t: scalar(db_path, f"SELECT COUNT(*) FROM {t}") for t in tables}


def map_db(kodi_home) -> pathlib.Path:
    return kodi_home.profile / "jellykodi_map.db"


def live_db(kodi_home) -> pathlib.Path:
    return kodi_home.database / "MyVideos150.db"


# --------------------------------------------------------------------------- #
# Step 1: full sync writes a complete Kodi library                             #
# --------------------------------------------------------------------------- #

def test_full_sync_writes_complete_kodi_library(kodi_home, sidecar, ipc):
    status = wait_full_synced(ipc)
    # STATUS surface the brief asks to see settle: syncing false, non-null
    # last_full_sync (checked above), library counts, and sync_progress shape.
    assert status["library_items"] == 13
    assert status["library_gen"] >= 1
    assert set(status["sync_progress"]) == {"pass", "written", "total"}
    assert status["last_error"] is None

    db = live_db(kodi_home)
    # movie/tvshow/season/episode counts — see the mapped-content derivation
    # in the module docstring (3/1/2/6, boxset adds sets==1).
    assert scalar(db, "SELECT COUNT(*) FROM movie") == 3
    assert scalar(db, "SELECT COUNT(*) FROM tvshow") == 1
    assert scalar(db, "SELECT COUNT(*) FROM seasons") == 2
    assert scalar(db, "SELECT COUNT(*) FROM episode") == 6
    assert scalar(db, "SELECT COUNT(*) FROM sets") == 1

    # The two seeded plugin-root path rows (schema::FkCache::init).  Only the
    # tvshows root (idPath 2) carries useFolderNames=1; the movies root is
    # seeded with useFolderNames unset (NULL), exactly as the daemon writes it.
    path_rows = rows(
        db,
        "SELECT idPath, strPath, strContent, strScraper, useFolderNames FROM path ORDER BY idPath",
    )
    assert path_rows == [
        (1, "plugin://plugin.video.jellykodi/movies/", "movies", "metadata.local", None),
        (2, "plugin://plugin.video.jellykodi/tvshows/", "tvshows", "metadata.local", 1),
    ]

    # Populated metadata tables (spot checks against the fixture facts).
    assert scalar(db, "SELECT COUNT(*) FROM art") >= 12  # >=3 rows per media item
    poster = scalar(
        db,
        "SELECT COUNT(*) FROM art WHERE media_type='movie' AND type='poster' AND url <> ''",
    )
    assert poster == 3
    # ImageTags gate: only jf-movie-2160 and jf-movie-multi carry Thumb.
    assert scalar(db, "SELECT COUNT(*) FROM art WHERE media_type='movie' AND type='landscape'") == 2

    assert scalar(db, "SELECT COUNT(*) FROM uniqueid") == 14
    assert scalar(db, "SELECT value FROM uniqueid WHERE media_type='movie' AND type='imdb' AND media_id=1") == "tt0000001"
    # Episodes inherit the show's imdb (episode_provider_pairs).
    assert scalar(db, "SELECT COUNT(*) FROM uniqueid WHERE media_type='episode' AND value='tt0000002'") == 6

    # 3 movies + 1 show + 6 episodes — episodes carry CommunityRating too
    # (JF 12 parity surface; the fixture models it since the shape fix).
    assert scalar(db, "SELECT COUNT(*) FROM rating") == 10
    assert rows(db, "SELECT rating FROM rating WHERE media_type='movie' ORDER BY media_id") == [(7.4,), (8.1,), (6.9,)]

    assert scalar(db, "SELECT COUNT(*) FROM genre_link") == 5
    assert scalar(db, "SELECT COUNT(*) FROM studio_link") == 4

    # 22 for single-source media plus jf-ep-sib's second version file (the
    # jf-ep-sib-alt alternate carries its own video+audio pair).
    assert scalar(db, "SELECT COUNT(*) FROM streamdetails") == 26
    # jf-movie-multi's primary source ms-2160: video + audio + 4 subtitles.
    assert scalar(
        db,
        "SELECT COUNT(*) FROM streamdetails WHERE idFile=(SELECT idFile FROM movie WHERE c00='JF Sample Movie Multi')",
    ) == 6

    # The staging swap must preserve Kodi's schema version row.
    assert scalar(db, "SELECT idVersion FROM version") == 150

    # Populated actor_link (the brief's literal expectation, running for real
    # since the Task 8 fix report ruling 1): item People credits carry
    # Type="Actor" (e2e/fixtures/library.py::_people), which
    # schema.rs::insert_cast links into actor/actor_link.  Every fixture
    # credit is a cast credit, so all three credited names must link.
    actor_links = scalar(db, "SELECT COUNT(*) FROM actor_link")
    assert actor_links > 0, "actor_link must be populated"
    linked_names = {
        r[0]
        for r in rows(
            db,
            "SELECT DISTINCT a.name FROM actor_link al JOIN actor a ON a.actor_id=al.actor_id",
        )
    }
    assert linked_names == {"Amara Voss", "Bela Quill", "Corvin Dash"}


# --------------------------------------------------------------------------- #
# Step 2: multi-library series merge                                          #
# --------------------------------------------------------------------------- #

def test_multi_library_series_merge_single_tvshow(kodi_home, sidecar, ipc):
    wait_full_synced(ipc)
    db = live_db(kodi_home)

    # Exactly ONE tvshow row for jf-show — the seasons/episodes carry
    # SeriesId=jf-show-alt and must merge into the root's row (schema.rs
    # shows_by_title fallback), not mint a second show.
    assert scalar(db, "SELECT COUNT(*) FROM tvshow") == 1
    id_show = scalar(db, "SELECT idShow FROM tvshow")
    assert scalar(db, "SELECT c00 FROM tvshow") == "JF Show"

    # Valid tvshowlinkpath entries: exactly one, resolving to the seeded
    # tvshows root path row.
    links = rows(db, "SELECT idShow, idPath FROM tvshowlinkpath")
    assert links == [(id_show, 2)]
    assert scalar(db, "SELECT COUNT(*) FROM path WHERE idPath=2") == 1

    # Every season/episode resolves to that single idShow.
    assert scalar(db, "SELECT COUNT(*) FROM seasons WHERE idShow=?", (id_show,)) == 2
    assert scalar(db, "SELECT COUNT(*) FROM episode WHERE idShow=?", (id_show,)) == 6
    # ... and every mapped season/episode row agrees (map.kodi_id -> DB row).
    # (Two read-only DBs, so the join happens here, not in SQL.)
    mdb = map_db(kodi_home)
    mapped_seasons = {r[0] for r in rows(mdb, "SELECT kodi_id FROM map WHERE kind='season'")}
    assert mapped_seasons == {r[0] for r in rows(db, "SELECT idSeason FROM seasons WHERE idShow=?", (id_show,))}
    mapped_episodes = {r[0] for r in rows(mdb, "SELECT kodi_id FROM map WHERE kind='episode'")}
    assert mapped_episodes == {r[0] for r in rows(db, "SELECT idEpisode FROM episode WHERE idShow=?", (id_show,))}
    # The merged show is mapped exactly once.
    assert rows(mdb, "SELECT jellyfin_id, kind, kodi_id FROM map WHERE kind='tvshow'") == [("jf-show", "tvshow", id_show)]


# --------------------------------------------------------------------------- #
# Step 3: multi-version movie                                                 #
# --------------------------------------------------------------------------- #

def test_multi_version_movie_rows(kodi_home, sidecar, ipc):
    wait_full_synced(ipc)
    db = live_db(kodi_home)
    multi_id = scalar(db, "SELECT idMovie FROM movie WHERE c00='JF Sample Movie Multi'")
    primary_file = scalar(db, "SELECT idFile FROM movie WHERE idMovie=?", (multi_id,))

    # `hasVideoVersions` is a movie_view column (EXISTS over videoversion rows
    # whose idFile differs from movie.idFile); the multi movie must report 1
    # and the single-version movies 0.
    assert rows(db, "SELECT DISTINCT hasVideoVersions FROM movie_view WHERE idMovie=?", (multi_id,)) == [(1,)]
    assert rows(
        db,
        "SELECT DISTINCT hasVideoVersions FROM movie_view WHERE idMovie<>?",
        (multi_id,),
    ) == [(0,)]

    # videoversiontype rows for both MediaSource labels (+ the Standard 40400).
    labels = {r[0] for r in rows(db, "SELECT name FROM videoversiontype")}
    assert {"Standard", "2160p HEVC TrueHD Atmos DV HDR10Plus", "1080p AVC TrueHD Atmos"} <= labels

    # videoversion links the primary and the alternate files row.
    versions = rows(
        db,
        "SELECT vv.idFile, vv.idType, f.strFilename, vvt.name FROM videoversion vv "
        "JOIN files f ON f.idFile=vv.idFile JOIN videoversiontype vvt ON vvt.id=vv.idType "
        "WHERE vv.idMedia=? AND vv.media_type='movie' ORDER BY vv.idFile",
        (multi_id,),
    )
    assert len(versions) == 2
    by_file = {v[0]: v for v in versions}
    assert primary_file in by_file
    (alt_file,) = [f for f in by_file if f != primary_file]
    # Default (highest playback_rank) source ms-2160 owns the movie's own
    # file row; ms-1080 becomes a separate alternate files row.
    assert "source=ms-2160" in by_file[primary_file][2]
    assert by_file[primary_file][3] == "2160p HEVC TrueHD Atmos DV HDR10Plus"
    assert "source=ms-1080" in by_file[alt_file][2]
    assert by_file[alt_file][3] == "1080p AVC TrueHD Atmos"
    # The alternate file is a plain files row under the movies plugin root.
    assert scalar(db, "SELECT idPath FROM files WHERE idFile=?", (alt_file,)) == 1


# --------------------------------------------------------------------------- #
# Step 4: BoxSet membership                                                   #
# --------------------------------------------------------------------------- #

def test_boxset_membership_links_both_movies(kodi_home, sidecar, ipc):
    wait_full_synced(ipc)
    db = live_db(kodi_home)

    # A sets row for jf-boxset (schema.rs insert_boxset).
    assert scalar(db, "SELECT COUNT(*) FROM sets") == 1
    id_set = scalar(db, "SELECT idSet FROM sets")
    assert scalar(db, "SELECT strSet FROM sets WHERE idSet=?", (id_set,)) == "JF Boxed Set"

    # Both member movies linked via movie.idSet (set_movie_collections),
    # reached through the boxset's LinkedChildren query.
    members = rows(
        db,
        "SELECT c00 FROM movie WHERE idSet=? ORDER BY c00",
        (id_set,),
    )
    assert members == [("JF Sample Movie 1080",), ("JF Sample Movie 2160",)]
    # The non-member movie stays unlinked.
    assert scalar(db, "SELECT idSet FROM movie WHERE c00='JF Sample Movie Multi'") is None


# --------------------------------------------------------------------------- #
# Step 5: map DB                                                              #
# --------------------------------------------------------------------------- #

def test_map_db_rows_meta_and_siblings(kodi_home, sidecar, ipc):
    status = wait_full_synced(ipc)
    mdb = map_db(kodi_home)

    # Map row count equals the mapped CONTENT item count: 3 movies + 1 series
    # + 2 seasons + 6 episodes + 1 boxset = 13 (full derivation in the module
    # docstring: excludes Person items and the sibling version id
    # jf-ep-sib-alt, which is a MediaSource of jf-ep-sib, not an item).
    # Meta `last_count` carries the same number.
    assert scalar(mdb, "SELECT COUNT(*) FROM map") == 13
    assert scalar(mdb, "SELECT v FROM meta WHERE k='last_count'") == "13"
    assert status["library_items"] == 13

    # meta.last_full_sync is set (the map rebuild stamps it).
    assert scalar(mdb, "SELECT v FROM meta WHERE k='last_full_sync'")

    # Sibling coverage marker: the full sync's MediaSources coverage was
    # complete, so rebuild_and_finalize records sibling_map_v = "1".
    assert scalar(mdb, "SELECT v FROM meta WHERE k='sibling_map_v'") == "1"

    # Sibling rows are MediaSource alias -> owning item (item_sibling_pairs):
    # the multi-version movie's two sources and each episode's source alias.
    sibling_pairs = set(rows(mdb, "SELECT sibling_id, primary_id FROM sibling_map"))
    assert ("ms-2160", "jf-movie-multi") in sibling_pairs
    assert ("ms-1080", "jf-movie-multi") in sibling_pairs
    assert ("jf-ms-jf-ep-sib", "jf-ep-sib") in sibling_pairs

    # ---- sibling_map jf-ep-sib-alt -> jf-ep-sib -----------------------------
    # The brief's pair, asserted after full sync exactly as worded.  The
    # fixture models jf-ep-sib as a merged two-version episode whose second
    # MediaSource Id is the sibling id jf-ep-sib-alt (e2e/fixtures/library.py),
    # so the full sync records the row directly from item_sibling_pairs and
    # delta-time reconcile_siblings (refresh_item_versions) re-asserts it.
    # Task 9 note: "toggle played on jf-ep-sib-alt only" must drive the
    # sibling id through the harness's playback-stop EVENT / userdata delta —
    # a source id is not an item, so POST /__admin/mutate set_played rejects
    # it; the played state then reaches the PRIMARY's file via
    # resolve_file_id's lookup_sibling fallback (probe-verified).
    assert ("jf-ep-sib-alt", "jf-ep-sib") in sibling_pairs


# --------------------------------------------------------------------------- #
# Step 6: shrink guard aborts the swap                                        #
# --------------------------------------------------------------------------- #

def test_shrink_guard_aborts_swap(repo_root, kodi_home, fake_jellyfin):
    base = fake_jellyfin.base_url
    db = live_db(kodi_home)

    # First sync: populate the live DB + map on daemon #1, then stop it.
    sc1 = build_sidecar(repo_root=repo_root, kodi_home=kodi_home, fake_base_url=base)
    try:
        sc1.wait_ready()
        wait_full_synced(sc1.send)
    finally:
        sc1.stop()
    pre_counts = table_counts(db)
    assert pre_counts["movie"] == 3 and pre_counts["episode"] == 6

    try:
        # Restore pristine state, then shrink below 50% of the prior map count
        # (13): keep 3 movies + the boxset = 4 mapped items, 4 < 13 * 0.5.
        admin_post(base, "/__admin/reset")
        for item_id in SHRINK_DROP:
            admin_post(base, "/__admin/mutate", {"op": "remove_item", "id": item_id})

        # Freeze the KodiSyncQueue delta plane: the removals would otherwise be
        # consumed by the restarted daemon's startup catch-up, whose
        # delete_mapped also prunes map rows — shrinking the guard's baseline
        # and deleting live rows before the shrink check runs.  Step 6 needs
        # both DBs untouched, so the delta plane is faulted (and cleared below).
        admin_post(base, "/__admin/fault", {"path_needle": "KodiSyncQueue", "status": 500})

        # Restart against the shrunken library (new Sidecar, same kodi_home)
        # and request the fresh full sync ("RESYNC triggers a full sync"; with
        # a non-empty map a restart alone runs only the delta catch-up).
        sc2 = build_sidecar(repo_root=repo_root, kodi_home=kodi_home, fake_base_url=base)
        try:
            sc2.wait_ready()
            assert sc2.send("RESYNC")["queued"] is True
            status = wait_status(
                sc2.send,
                lambda s: s["last_error"] or s["last_full_sync"],
                timeout=90,
                what="shrink-guard sync attempt (last_error or last_full_sync)",
            )
        finally:
            sc2.stop()
    finally:
        admin_post(base, "/__admin/faults/clear")
        admin_post(base, "/__admin/reset")

    # Swap aborted: the full sync failed with the shrink-guard error instead of
    # completing, so last_full_sync is still unset.
    assert status["last_full_sync"] is None
    assert status["last_error"] is not None
    assert "aborted swap" in status["last_error"]
    assert "protect the live library" in status["last_error"]
    # The guard never implies a Kodi restart.
    assert status["needs_restart"] is False

    # Pre-shrink row counts preserved: the live DB is byte-for-byte the
    # post-first-sync state (the aborted build never swapped).
    assert table_counts(db) == pre_counts
    # The aborted staging build is cleaned up (StagingCleanup) and the map DB
    # still holds the pre-shrink 13 rows.
    assert not any(kodi_home.temp.glob("*_jellykodi_staging*.db"))
    assert scalar(map_db(kodi_home), "SELECT COUNT(*) FROM map") == 13


# --------------------------------------------------------------------------- #
# Step 7: swap fallback path under a write lock                               #
# --------------------------------------------------------------------------- #

def test_swap_fallback_or_online_backup_stays_coherent(repo_root, kodi_home, fake_jellyfin):
    base = fake_jellyfin.base_url
    db = live_db(kodi_home)

    # Hold a write transaction and an open connection on MyVideos150.db across
    # the sync. The in-place SQLite online backup hits the write lock, and the
    # file-replacement fallback must defer until the live DB is quiesced rather
    # than renaming/unlinking sidecars under an open connection. Once the
    # connection closes, the daemon's retry publishes coherently.
    lock = sqlite3.connect(db, isolation_level=None)
    lock.execute("BEGIN IMMEDIATE")
    inode_before = db.stat().st_ino
    sc = build_sidecar(repo_root=repo_root, kodi_home=kodi_home, fake_base_url=base)
    try:
        sc.wait_ready()
        deferred = wait_status(
            sc.send,
            lambda s: bool(s.get("last_error"))
            and "busy with open connections" in str(s.get("last_error")),
            timeout=90,
            what="deferred replacement while live DB has open connections",
        )
        assert deferred["last_full_sync"] is None
        assert db.stat().st_ino == inode_before
        lock.execute("ROLLBACK")
        lock.close()
        lock = None
        status = wait_full_synced(sc.send, timeout=60)
    finally:
        sc.stop()
        if lock is not None:
            try:
                lock.execute("ROLLBACK")
            finally:
                lock.close()

    # Third state guard: a fresh last_full_sync coexisting with a last_error is
    # a genuine third outcome outside the brief's pair (a swap-time daemon error
    # never stamps last_full_sync and so fails earlier at the wait) — this must
    # fail loudly, never green as xfail.
    if status["last_full_sync"] is None or status["last_error"] is not None:
        pytest.fail(f"third state instead of a swap outcome: STATUS={status}")

    # Both branches: the swap applied a complete library and the DB is sound.
    counts = table_counts(db)
    assert counts["movie"] == 3
    assert counts["episode"] == 6
    assert counts["sets"] == 1
    assert scalar(db, "SELECT idVersion FROM version") == 150
    assert scalar(db, "PRAGMA integrity_check") == "ok"

    # The pre-swap recovery snapshot (schema.rs snapshot_to_backup) is taken in
    # both swap paths and stays a valid SQLite file holding the old state.
    bak = db.with_name("MyVideos150.db.jellykodi.bak")
    assert bak.is_file()
    assert scalar(bak, "PRAGMA integrity_check") == "ok"

    # The brief accepts either coherent outcome, and each is asserted by its
    # file-identity signature: the rename fallback replaces the target with a
    # NEW inode (staging renamed over it) and needs_restart=true; a winning
    # online backup updates the live inode in place and needs_restart=false.
    if status["needs_restart"]:
        assert db.stat().st_ino != inode_before
    else:
        assert db.stat().st_ino == inode_before


def test_manual_resync_defers_while_database_busy_and_resumes_after_close(
    repo_root, kodi_home, fake_jellyfin
):
    base = fake_jellyfin.base_url
    db = live_db(kodi_home)
    sc = build_sidecar(repo_root=repo_root, kodi_home=kodi_home, fake_base_url=base)
    lock = None
    try:
        sc.wait_ready()
        status1 = wait_full_synced(sc.send, timeout=60)
        t1 = status1["last_full_sync"]

        lock = sqlite3.connect(db, isolation_level=None)
        lock.execute("BEGIN IMMEDIATE")
        assert sc.send("RESYNC")["queued"] is True
        wait_status(
            sc.send,
            lambda s: bool(s.get("last_error"))
            and "busy with open connections" in str(s.get("last_error")),
            timeout=90,
            what="manual resync deferred while live DB is busy",
        )
        lock.execute("ROLLBACK")
        lock.close()
        lock = None

        status2 = wait_status(
            sc.send,
            lambda s: not s["syncing"]
            and bool(s.get("last_full_sync"))
            and s["last_full_sync"] != t1
            and not s.get("last_error"),
            timeout=60,
            what="manual resync completes after live DB is quiesced",
        )
        assert status2["last_full_sync"] != t1
    finally:
        sc.stop()
        if lock is not None:
            try:
                lock.execute("ROLLBACK")
            finally:
                lock.close()


# --------------------------------------------------------------------------- #
# Step 8: backup artifact                                                     #
# --------------------------------------------------------------------------- #

def test_backup_artifact_holds_pre_swap_state(kodi_home, fake_jellyfin, sidecar, ipc):
    base = fake_jellyfin.base_url
    db = live_db(kodi_home)
    bak = db.with_name("MyVideos150.db.jellykodi.bak")

    # First sync populates the live DB; snapshot its row counts as the
    # pre-swap reference for the second swap below.
    status1 = wait_full_synced(ipc)
    pre_counts = table_counts(db)
    t1 = status1["last_full_sync"]

    try:
        # Freeze the delta plane so the removal below cannot be applied by the
        # 1s KodiSyncQueue poll (Task 9 machinery must not change the DB here).
        admin_post(base, "/__admin/fault", {"path_needle": "KodiSyncQueue", "status": 500})
        # Drop one mapped episode so the second sync sees a DIFFERENT library
        # (12 items, still above the 50% shrink floor) and the pre/post swap
        # states are distinguishable in the row counts.
        admin_post(base, "/__admin/mutate", {"op": "remove_item", "id": "jf-ep-unaired"})

        assert ipc("RESYNC")["queued"] is True
        status2 = wait_status(
            ipc,
            lambda s: not s["syncing"] and s["last_full_sync"] and s["last_full_sync"] != t1,
            timeout=90,
            what="second full sync (new last_full_sync)",
        )
    finally:
        admin_post(base, "/__admin/faults/clear")
        admin_post(base, "/__admin/reset")

    # A successful swap (no write lock here): in-place online backup.
    assert status2["needs_restart"] is False

    # MyVideos150.db.jellykodi.bak (schema.rs snapshot_to_backup naming:
    # target.with_extension("db.jellykodi.bak")) sits next to the live DB.
    assert bak.is_file()

    # It opens as a valid SQLite file at Kodi's schema version.
    assert scalar(bak, "SELECT idVersion FROM version") == 150
    assert scalar(bak, "PRAGMA integrity_check") == "ok"

    # PRE-swap row counts: the backup is the state BEFORE the second swap
    # (the first sync's 13-item build), while the live DB now holds the
    # 12-item second build (jf-ep-unaired removed) — proving the backup is the
    # pre-swap snapshot and not a copy of the new DB.
    bak_counts = table_counts(bak)
    assert bak_counts == pre_counts
    assert bak_counts["episode"] == 6
    post_counts = table_counts(db)
    assert post_counts["movie"] == 3
    assert post_counts["episode"] == pre_counts["episode"] - 1
    assert post_counts["sets"] == 1
