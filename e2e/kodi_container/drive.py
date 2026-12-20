#!/usr/bin/env python3
"""Drive REAL Kodi over JSON-RPC (Task 14 — real-Kodi container tier).

Runs on the HOST against 127.0.0.1:8080 (the container publishes nothing;
`--network host` puts Kodi's webserver on the host loopback). Plain stdlib
urllib JSON-RPC posts only — no third-party deps.

Assertion groups (the Task 14 brief, Step 3):
  1. Addons.GetAddonDetails reports plugin.video.jellykodi enabled.
  2. VideoLibrary.GetMovies returns the synced fixture movies after the first
     full sync — the staging swap lands in a DB real Kodi already holds open:
     run.sh's fake gates the sync endpoints until this script has observed the
     pre-swap empty library (Kodi creates and opens its own MyVideos DB for
     that first query), then releases the sync and the swap's in-place SQLite
     backup must become visible through Kodi's held-open connection.
  3. Player.Open with plugin://plugin.video.jellykodi/?mode=play&id=jf-movie-multi
     yields a playing video whose file matches the resolved stream URL. The
     resolved ListItem's tag also surfaces here via Player.GetItem's
     streamdetails — resolve_play sets it with InfoTagVideo.addVideoStream /
     addAudioStream for the picked source (ms-2160: hevc 3840x2160 / truehd
     8ch), so this is direct evidence those setters exist and serialize in
     this Kodi build.
  4. JSONRPC.Introspect confirms the JSON-RPC surface this build exposes, and
     the InfoTagVideo setters default.py uses are verified to exist in this
     Kodi build by executing the shipped shim in it: render_items calls the
     setters sequentially inside guarded blocks, so the metadata that reaches
     Files.GetDirectory proves the whole chain ran (a missing setter raises
     AttributeError and truncates its block). NOTE: JSON-RPC Introspect
     enumerates the JSON-RPC API only — it cannot list Python API methods, so
     the setter proof is the executed-path evidence below (plus the
     introspected property enum telling us which fields can carry it — Kodi
     21.2 serializes it as items.enums on List.Fields.Files). The two stream
     setters are covered by group 3: widget items carry no streamdetails
     against the fake (it serves items without the top-level MediaStreams
     field real Jellyfin provides), so a listing-side check would be vacuous.
  5. A mode=widget plugin URL produces items via Files.GetDirectory.

Env: KODI_URL (default http://127.0.0.1:8080), FAKE_URL (required),
     SYNC_GATE (optional — see group 2), *_WAIT_SECS timeouts.
"""

from __future__ import annotations

import base64
import json
import os
import pathlib
import sys
import time
import urllib.request

KODI_URL = os.environ.get("KODI_URL", "http://127.0.0.1:8080").rstrip("/")
FAKE_URL = os.environ["FAKE_URL"].rstrip("/")
SYNC_GATE = os.environ.get("SYNC_GATE", "")

ADDON_ID = "plugin.video.jellykodi"
SYNC_WAIT_SECS = float(os.environ.get("SYNC_WAIT_SECS", "180"))
PLAY_WAIT_SECS = float(os.environ.get("PLAY_WAIT_SECS", "60"))
WIDGET_WAIT_SECS = float(os.environ.get("WIDGET_WAIT_SECS", "90"))

EXPECTED_MOVIE_TITLES = [
    "JF Sample Movie 1080",
    "JF Sample Movie 2160",
    "JF Sample Movie Multi",
]
MOVIE_1080_PLOT = "Synthetic 1080p sample movie with a resume point."
PLAY_ITEM_ID = "jf-movie-multi"
PLAY_PLUGIN_URL = f"plugin://{ADDON_ID}/?mode=play&id={PLAY_ITEM_ID}"
EXPECTED_STREAM_URL = f"{FAKE_URL}/Videos/{PLAY_ITEM_ID}/stream"

# List.Fields entries that carry the InfoTagVideo setter output.
# REQUIRED_LIST_FIELDS back the setter assertions below: if a Kodi build does
# not expose one, the tier must FAIL explicitly rather than silently skip the
# assertion. sorttitle/tagline are requested when exposed but no check depends
# on them.
REQUIRED_LIST_FIELDS = [
    "title", "year", "plot", "genre", "studio", "mpaa", "rating", "resume",
    "cast", "uniqueid", "runtime", "streamdetails",
    "showtitle", "season", "episode",
]
OPTIONAL_LIST_FIELDS = ["sorttitle", "tagline"]
DESIRED_LIST_FIELDS = REQUIRED_LIST_FIELDS + OPTIONAL_LIST_FIELDS

RESULTS: list[tuple[str, bool, str]] = []


def check(name: str, ok: bool, detail: str = "") -> None:
    RESULTS.append((name, bool(ok), detail))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" — {detail}" if detail else ""), flush=True)


class KodiRpcError(RuntimeError):
    pass


class KodiRpc:
    def __init__(self, base_url: str):
        self.url = base_url + "/jsonrpc"
        self._id = 0

    def call(self, method: str, params=None):
        self._id += 1
        payload = {"jsonrpc": "2.0", "id": self._id, "method": method}
        if params is not None:
            payload["params"] = params
        req = urllib.request.Request(
            self.url,
            data=json.dumps(payload).encode(),
            headers={"Content-Type": "application/json"},
        )
        auth = os.environ.get("KODI_RPC_AUTH")
        if auth:
            req.add_header("Authorization", "Basic " + base64.b64encode(auth.encode()).decode())
        with urllib.request.urlopen(req, timeout=30) as resp:
            body = json.loads(resp.read().decode())
        if "error" in body:
            raise KodiRpcError(f"{method}: {body['error']}")
        return body.get("result")


def wait_until(desc: str, timeout: float, fn, interval: float = 1.0):
    """Poll fn() until it returns a truthy value; raise with the last value."""
    deadline = time.monotonic() + timeout
    last = None
    while True:
        try:
            last = fn()
            if last:
                return last
        except Exception as exc:  # noqa: BLE001 - keep polling, report at the end
            last = exc
        if time.monotonic() >= deadline:
            raise TimeoutError(f"{desc}: not reached within {timeout:.0f}s (last: {last!r})")
        time.sleep(interval)


def find_string_enum(node) -> list[str]:
    """Depth-first hunt for the first string enum in an introspect schema node.

    Kodi serializes field enums under ``items.enums`` (plural — Kodi 21.2);
    plain JSON Schema uses ``enum``. Accept both.
    """
    if isinstance(node, dict):
        for key in ("enums", "enum"):
            enum = node.get(key)
            if isinstance(enum, list) and all(isinstance(v, str) for v in enum):
                return list(enum)
        for value in node.values():
            found = find_string_enum(value)
            if found:
                return found
    elif isinstance(node, list):
        for value in node:
            found = find_string_enum(value)
            if found:
                return found
    return []


def playlist_item_path_key(types: dict) -> str:
    """Which Playlist.Item member carries a raw path on this build (file/path)."""
    item = types.get("Playlist.Item") or {}
    for member in item.get("oneOf") or []:
        props = member.get("properties") or {}
        for key in ("file", "path"):
            if key in props:
                return key
    return "file"


def main() -> int:
    rpc = KodiRpc(KODI_URL)
    t0 = time.monotonic()

    # ---- JSONRPC.Introspect (fetched once; asserted in group 4) ----------
    introspect = rpc.call("JSONRPC.Introspect")
    methods = introspect.get("methods") or {}
    types = introspect.get("types") or {}
    # Files.GetDirectory's `properties` $ref List.Fields.Files (which extends
    # Item.Fields.Base; List.Fields.All is a sibling). Use the introspected
    # enum so this adapts to what the build actually accepts.
    list_fields = (
        find_string_enum(types.get("List.Fields.Files"))
        or find_string_enum(types.get("List.Fields.All"))
        or find_string_enum(types.get("Item.Fields.Base"))
    )
    props = [p for p in DESIRED_LIST_FIELDS if not list_fields or p in list_fields]
    missing_required = [p for p in REQUIRED_LIST_FIELDS if p not in props]
    missing_optional = [p for p in OPTIONAL_LIST_FIELDS if p not in props]
    print(f"[kodi] introspect: {len(methods)} methods, {len(types)} types; "
          f"requesting list fields {props}", flush=True)
    check("introspect.required_list_fields", not missing_required,
          f"missing={missing_required}" if missing_required
          else f"all {len(REQUIRED_LIST_FIELDS)} required fields exposed")
    if missing_optional:
        print(f"[kodi] introspect: optional list fields not exposed: "
              f"{missing_optional}", flush=True)

    # ---- group 1: the shipped addon is installed and enabled -------------
    addon_result = rpc.call(
        "Addons.GetAddonDetails",
        {"addonid": ADDON_ID, "properties": ["enabled", "name", "version"]},
    ) or {}
    # Kodi 21 returns {"addon": {...}}; accept legacy/alternate wrappings too.
    details = addon_result.get("addon") or addon_result.get("details") or addon_result
    check("addon.GetAddonDetails.enabled",
          details.get("enabled") is True,
          f"details={json.dumps(details, sort_keys=True)}")

    # ---- group 2: staging swap into a DB real Kodi holds open ------------
    def movie_titles() -> list[str]:
        res = rpc.call("VideoLibrary.GetMovies", {"properties": ["title"]})
        return sorted(m.get("title") or "" for m in res.get("movies") or [])

    first_titles = movie_titles()
    print(f"[kodi] pre-swap GetMovies: {first_titles}", flush=True)
    if SYNC_GATE:
        check("library.pre_swap_empty",
              not first_titles,
              f"library must be empty before the gated sync swaps: {first_titles}")
        pathlib.Path(SYNC_GATE).touch()
        print(f"[kodi] sync gate opened ({SYNC_GATE})", flush=True)
    else:
        print("[kodi] SYNC_GATE unset — pre-swap emptiness not asserted", flush=True)

    def all_synced():
        titles = movie_titles()
        return titles if set(EXPECTED_MOVIE_TITLES).issubset(set(titles)) else None

    synced = wait_until("synced fixture movies", SYNC_WAIT_SECS, all_synced)
    check("library.GetMovies.after_full_sync",
          set(synced) == set(EXPECTED_MOVIE_TITLES),
          f"movies={synced}")
    print(f"[kodi] post-swap GetMovies: {synced} "
          f"(after {time.monotonic() - t0:.0f}s)", flush=True)

    # ---- group 3: Player.Open -> playing video, file = stream URL --------
    item_key = playlist_item_path_key(types)
    open_result = rpc.call("Player.Open", {"item": {item_key: PLAY_PLUGIN_URL}})
    check("play.Player.Open", open_result == "OK",
          f"item={{'{item_key}': {PLAY_PLUGIN_URL!r}}} -> {open_result!r}")

    playerid = None
    try:
        def active_video_player():
            nonlocal playerid
            for p in rpc.call("Player.GetActivePlayers") or []:
                if p.get("type") == "video":
                    playerid = p.get("playerid")
                    return playerid is not None
            return False

        # The synthetic AVI is tiny and decodes fast, so the playing window can
        # be under a second: poll tightly instead of once per second.
        wait_until("video player active", PLAY_WAIT_SECS, active_video_player, interval=0.05)

        playing = {}

        def playing_props():
            p = rpc.call("Player.GetProperties",
                         {"playerid": playerid,
                          "properties": ["type", "speed", "time", "totaltime",
                                         "videostreams", "audiostreams", "subtitles"]})
            if p.get("type") != "video" or p.get("speed") != 1:
                return None
            # Capture the item while the player is alive; it can reach EOF
            # before a separate follow-up call.
            playing["item"] = (rpc.call(
                "Player.GetItem",
                {"playerid": playerid,
                 "properties": ["file", "title", "streamdetails"]},
            ) or {}).get("item") or {}
            return p

        props_playing = wait_until("player reporting a playing video",
                                   PLAY_WAIT_SECS, playing_props, interval=0.05)
        check("play.GetProperties.playing_video",
              props_playing.get("type") == "video" and props_playing.get("speed") == 1,
              f"type={props_playing.get('type')!r} speed={props_playing.get('speed')!r} "
              f"totaltime={props_playing.get('totaltime')!r} "
              f"videostreams={len(props_playing.get('videostreams') or [])} "
              f"subtitles={len(props_playing.get('subtitles') or [])}")

        item = playing.get("item") or {}
        played_file = (item.get("file") or "").rstrip("/")
        check("play.file_matches_resolved_stream_url",
              played_file == EXPECTED_STREAM_URL,
              f"file={played_file!r} expected={EXPECTED_STREAM_URL!r}")

        # InfoTagVideo.addVideoStream / addAudioStream evidence: the resolved
        # ListItem's tag (set by resolve_play for the picked source, ms-2160)
        # must serialize back through real Kodi. pick_source prefers the
        # highest-resolution direct source: hevc 3840x2160 / truehd 8ch.
        play_streams = item.get("streamdetails") or {}
        play_video = (play_streams.get("video") or [{}])[0]
        play_audio = (play_streams.get("audio") or [{}])[0]
        check("play.setters.addVideoStream",
              play_video.get("codec") == "hevc"
              and play_video.get("width") == 3840
              and play_video.get("height") == 2160,
              f"video={play_video}")
        check("play.setters.addAudioStream",
              play_audio.get("codec") == "truehd" and play_audio.get("channels") == 8,
              f"audio={play_audio}")
    finally:
        try:
            rpc.call("Player.Stop", {"playerid": playerid if playerid is not None else -1})
        except KodiRpcError:
            pass

    # ---- group 4: introspect + InfoTagVideo setter existence -------------
    check("introspect.methods_and_types",
          bool(methods) and bool(types),
          f"{len(methods)} methods / {len(types)} types on this build")
    required = [
        "Addons.GetAddonDetails", "Files.GetDirectory", "JSONRPC.Introspect",
        "Player.GetActivePlayers", "Player.GetItem", "Player.GetProperties",
        "Player.Open", "Player.Stop", "VideoLibrary.GetMovies",
    ]
    missing = [m for m in required if m not in methods]
    check("introspect.required_methods_present", not missing, f"missing={missing}")
    check("introspect.list_fields_enum", bool(list_fields),
          f"{len(list_fields)} enum values" if list_fields else
          "no enum found — fell back to a fixed property list")

    def widget_files(widget_type: str):
        url = f"plugin://{ADDON_ID}/?mode=widget&type={widget_type}"
        res = rpc.call("Files.GetDirectory",
                       {"directory": url, "properties": props, "media": "video"})
        return res.get("files") or []

    movie_files = wait_until("movie widget listing",
                             WIDGET_WAIT_SECS, lambda: widget_files("continue_watching") or None)
    movie_1080 = next(
        (f for f in movie_files if (f.get("label") or f.get("title")) == "JF Sample Movie 1080"),
        {},
    )
    if not movie_1080:
        check("setters.movie_item_present", False,
              f"'JF Sample Movie 1080' not in {[f.get('label') for f in movie_files]}")
    else:
        # render_items calls the setters sequentially inside guarded blocks:
        # block 1 (setMediaType, setTitle, setPlot, setYear, setDuration,
        # setResumePoint, addVideoStream, addAudioStream) then block 2
        # (setGenres, setStudios, setMpaa, setRating, setSortTitle, setTagLine,
        # setTvShowTitle, setSeason, setEpisode, setCast) then setUniqueIDs.
        # A missing setter raises AttributeError and truncates its block, so
        # late fields appearing (cast/uniqueid/streamdetails) prove the earlier
        # setters exist in this build too.
        check("setters.title", (movie_1080.get("label") or movie_1080.get("title"))
              == "JF Sample Movie 1080", repr(movie_1080.get("title")))
        check("setters.setYear", movie_1080.get("year") == 2021,
              f"year={movie_1080.get('year')!r}")
        check("setters.setPlot", movie_1080.get("plot") == MOVIE_1080_PLOT,
              f"plot={movie_1080.get('plot')!r}")
        genres = movie_1080.get("genre") or []
        check("setters.setGenres",
              {"Drama", "Sci-Fi"}.issubset(set(genres)), f"genre={genres}")
        studios = movie_1080.get("studio") or []
        check("setters.setStudios",
              "JF Synthetic Studios" in studios, f"studio={studios}")
        check("setters.setMpaa", movie_1080.get("mpaa") == "PG-13",
              f"mpaa={movie_1080.get('mpaa')!r}")
        rating = movie_1080.get("rating")
        check("setters.setRating",
              isinstance(rating, (int, float)) and abs(rating - 7.4) < 0.05,
              f"rating={rating!r}")
        resume = movie_1080.get("resume") or {}
        check("setters.setResumePoint",
              abs(float(resume.get("position") or 0) - 1234.0) < 1.0
              and abs(float(resume.get("total") or 0) - 5400.0) < 1.0,
              f"resume={resume}")
        cast = movie_1080.get("cast") or []
        cast_names = {c.get("name") for c in cast}
        check("setters.setCast",
              len(cast) >= 3 and "Amara Voss" in cast_names,
              f"cast={[(c.get('name'), c.get('role')) for c in cast]}")
        streams = movie_1080.get("streamdetails") or {}
        video = (streams.get("video") or [{}])[0]
        audio = (streams.get("audio") or [{}])[0]
        if video or audio:
            check("setters.addVideoStream",
                  video.get("codec") == "h264"
                  and video.get("width") == 1920 and video.get("height") == 1080,
                  f"video={video}")
            check("setters.addAudioStream",
                  audio.get("codec") == "aac" and audio.get("channels") == 2,
                  f"audio={audio}")
        else:
            # Expected against the fake: its items carry no top-level
            # MediaStreams field (real Jellyfin serves one for
            # fields=MediaStreams), so widget items ship no stream details and
            # render_items has nothing to set. The setters themselves are
            # proven on the resolved play item (play.setters.* above).
            print("[kodi] widget streamdetails empty (fake data model) — "
                  "setters covered by play.setters.addVideoStream/addAudioStream",
                  flush=True)
        unique_ids = movie_1080.get("uniqueid") or {}
        check("setters.setUniqueIDs",
              "tt0000001" in set(unique_ids.values()),
              f"uniqueid={unique_ids}")
        check("setters.setDuration",
              movie_1080.get("runtime") == 5400,
              f"runtime={movie_1080.get('runtime')!r}")

        # setTvShowTitle / setSeason / setEpisode only fire on episode items.
        # All three land in `showtitle`/`season`/`episode` list fields, and
        # render_items calls setTvShowTitle BEFORE setSeason and setEpisode
        # inside the same guarded block — so showtitle == "JF Show" alongside
        # season/episode proves the whole trio ran without raising.
        episode_files = wait_until(
            "episode widget listing", WIDGET_WAIT_SECS,
            lambda: widget_files("recently_added_episodes") or None)
        episode = next(
            (f for f in episode_files
             if isinstance(f.get("season"), int) and f.get("season") >= 1
             and isinstance(f.get("episode"), int) and f.get("episode") >= 1), {})
        check("setters.setTvShowTitle_setSeason_setEpisode",
              bool(episode) and episode.get("showtitle") == "JF Show",
              f"episode item={json.dumps(episode, sort_keys=True)[:300]}")

    # ---- group 5: mode=widget plugin URL produces items -----------------
    labels = [f.get("label") for f in movie_files]
    check("widget.Files.GetDirectory.items", len(movie_files) >= 1,
          f"{len(movie_files)} items: {labels}")
    check("widget.expected_item", "JF Sample Movie 1080" in labels, f"labels={labels}")
    item_urls = [(f.get("file") or "") for f in movie_files]
    check("widget.item_plugin_urls",
          bool(item_urls) and all(u.startswith(f"plugin://{ADDON_ID}/") for u in item_urls),
          f"files={item_urls}")

    # ---- summary ---------------------------------------------------------
    failed = [name for name, ok, _ in RESULTS if not ok]
    print(f"\n[kodi] {len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed "
          f"in {time.monotonic() - t0:.0f}s", flush=True)
    if failed:
        print(f"[kodi] FAILED: {', '.join(failed)}", flush=True)
        return 1
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as exc:  # noqa: BLE001 - surface a single loud failure
        print(f"[kodi] FATAL: {exc!r}", flush=True)
        sys.exit(1)
