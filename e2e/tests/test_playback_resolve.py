"""Task 6 — playback resolve + version selection (the PLAY flow).

Each test runs the real ``plugin.video.jellykodi/default.py`` headlessly (via
``run_plugin``) against the real jellykodi-rs daemon and the fake Jellyfin
server, and asserts only recorded behaviour: the resolved ListItem, the
``Dialog.select`` prompts, and the ``Window(10000)`` property bag.

One test function per brief step (Steps 1-10).
"""

from __future__ import annotations

import json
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

    def item(self, item_id: str) -> dict:
        for item in self._json("/__admin/state")["library"]["items"]:
            if item["Id"] == item_id:
                return item
        raise AssertionError(f"fake library has no item {item_id!r}")

    def mutate(self, op: str, **body):
        reply = self._json("/__admin/mutate", {"op": op, **body})
        assert reply.get("ok") is True, reply
        return reply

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
    """Client for library mutations (add_item etc.).  The autouse
    ``_pristine_fake`` fixture resets the shared fake before and after every
    test, so mutations never leak to other tests or later task files."""
    return FakeAdmin(fake_jellyfin.base_url)


def _is_hex(value: str) -> bool:
    return bool(value) and all(c in "0123456789abcdef" for c in value)


def _decoded_upnext(recorder) -> dict:
    blob = recorder.window_props.get("jellykodi.upnext_payload", "")
    assert _is_hex(blob), f"upnext payload is not hex: {blob!r}"
    return json.loads(bytes.fromhex(blob))


# ------------------------------------------------------------------- Step 1


def test_play_resolves_directplay_url_and_sets_resolved_listitem(
    fake_jellyfin, fake_admin, sidecar, recorder, run_plugin
):
    # Prompts off: this step is about the resolved ListItem, not the dialogs
    # (Steps 3 and 5 own the prompt semantics).  Resume stays applied
    # (resume_prompt == "false" suppresses the prompt only).
    recorder.settings["version_prompt"] = "false"
    recorder.settings["resume_prompt"] = "false"

    run_plugin({"mode": "play", "id": "jf-movie-1080"})

    assert len(recorder.resolved) == 1
    resolved = recorder.resolved[0]
    assert resolved["handle"] == 42
    assert resolved["succeeded"] is True
    li = resolved["listitem"]
    assert li is recorder.list_items[-1]

    playback = [
        r for r in fake_jellyfin.requests
        if r["method"] == "POST" and r["path"] == "/Items/jf-movie-1080/PlaybackInfo"
    ]
    assert playback, "expected a PlaybackInfo request"
    assert playback[-1]["body"]["StartTimeTicks"] == 12_340_000_000
    assert "AudioStreamIndex" not in playback[-1]["body"]
    assert "jellykodi.next_media_type" not in recorder.window_props

    # DirectPlay URL: the fixture source carries DirectStreamUrl, so the shim
    # resolves the direct stream (src/playback.rs stream_url_for).
    assert li.path == f"{fake_jellyfin.base_url}/Videos/jf-movie-1080/stream"

    assert li.properties["IsPlayable"] == "true"
    assert li.properties["StartOffset"] == "1234"

    tag = li.getVideoInfoTag()
    assert tag.media_type == "movie"
    assert tag.title == "JF Sample Movie 1080"
    assert tag.year == 2021
    assert tag.duration == 5400  # seconds from RunTimeTicks
    assert tag.resume_point == (1234.0, 5400.0)  # (pos, total) from ticks
    assert tag.unique_ids == {"imdb": "tt0000001", "tmdb": "100001"}
    assert tag.default_unique_id == "imdb"

    # The brief pins the universal-static DirectPlay form
    # `.../Videos/jf-movie-1080/stream?Static=true&MediaSourceId=` — that form is
    # produced (src/playback.rs:416) only for sources without a DirectStreamUrl.
    # Patch the one source to that shape via the sanctioned add_item op
    # (reset by the fake_admin fixture) and re-resolve.
    item = fake_admin.item("jf-movie-1080")
    item["MediaSources"][0]["DirectStreamUrl"] = None
    fake_admin.mutate("add_item", item=item)

    run_plugin({"mode": "play", "id": "jf-movie-1080"})
    li2 = recorder.resolved[-1]["listitem"]
    assert recorder.resolved[-1]["succeeded"] is True
    assert li2.path.startswith(
        fake_jellyfin.base_url + "/Videos/jf-movie-1080/stream?Static=true&MediaSourceId="
    )
    assert "MediaSourceId=jf-ms-movie-1080" in li2.path


# ------------------------------------------------------------------- Step 2


def test_play_filters_graphic_subtitles_and_keeps_text_subtitles(
    fake_jellyfin, sidecar, recorder, run_plugin
):
    # Regression guard for the 28-second CCurlFile freeze: graphic/bitmap
    # subtitle streams must never reach ListItem.setSubtitles.
    run_plugin({"mode": "play", "id": "jf-movie-multi", "source": "ms-2160"})

    assert recorder.resolved[-1]["succeeded"] is True
    li = recorder.resolved[-1]["listitem"]
    assert li.path == f"{fake_jellyfin.base_url}/Videos/jf-movie-multi/stream"

    playback = [
        r for r in fake_jellyfin.requests
        if r["method"] == "POST" and r["path"] == "/Items/jf-movie-multi/PlaybackInfo"
    ]
    assert playback, "expected a PlaybackInfo request"
    assert playback[-1]["body"]["MediaSourceId"] == "ms-2160"
    assert playback[-1]["body"]["AudioStreamIndex"] == 1

    base = fake_jellyfin.base_url
    assert li.subtitles == [
        f"{base}/Videos/jf-movie-multi/ms-2160/Subtitles/2/Stream.srt",
        f"{base}/Videos/jf-movie-multi/ms-2160/Subtitles/3/Stream.vtt",
    ]
    joined = " ".join(li.subtitles).lower()
    assert "pgs" not in joined
    assert "dvdsub" not in joined
    assert "vobsub" not in joined
    assert all(url.startswith(base + "/Videos/jf-movie-multi/ms-2160/") for url in li.subtitles)


# ------------------------------------------------------------------- Step 3


def test_version_prompt_selection_sticky_prefs_and_source_bypass(
    fake_jellyfin, fake_admin, sidecar, recorder, run_plugin
):
    # The fixture's two versions share one DirectStreamUrl, so the chosen
    # source is invisible in the URL; patch both to the static-URL form
    # (no DirectStreamUrl) so the resolved URL carries its MediaSourceId.
    item = fake_admin.item("jf-movie-multi")
    for source in item["MediaSources"]:
        source["DirectStreamUrl"] = None
    fake_admin.mutate("add_item", item=item)
    url_prefix = fake_jellyfin.base_url + "/Videos/jf-movie-multi/stream?Static=true&MediaSourceId="

    # 1) version_prompt="true", no source= -> "Choose Version" prompt; the
    #    queued answer 1 picks the 1080p version.  (The fake's PlaybackInfo
    #    always appends a synthesized transcode source, so the prompt carries
    #    the two version labels PLUS the transcode label; index 1 is ms-1080.)
    recorder.select_answers.append(1)
    run_plugin({"mode": "play", "id": "jf-movie-multi"})

    prompt = recorder.dialogs[-1]
    assert prompt == {
        "type": "select",
        "heading": "Choose Version",
        "options": [
            "2160p HEVC TrueHD Atmos DV HDR10Plus",
            "1080p AVC TrueHD Atmos",
            "2160p 4320p H264 AAC (Transcode)",
        ],
    }
    li = recorder.resolved[-1]["listitem"]
    assert recorder.resolved[-1]["succeeded"] is True
    assert li.path.startswith(url_prefix)
    assert "MediaSourceId=ms-1080" in li.path
    assert recorder.window_props["jellykodi.media_source_id"] == "ms-1080"
    assert recorder.window_props["jellykodi.version_name"] == "1080p AVC TrueHD Atmos"
    assert recorder.window_props["jellykodi.version_tier"] == "1080"

    # 2) Sticky: the window props record the preference; the Up Next play_url
    #    (service.py _sticky_play_url) replays them as prefer_* params with
    #    auto_version=true, which skips the dialog and keeps the same source.
    dialogs_before = len(recorder.dialogs)
    run_plugin(
        {
            "mode": "play",
            "id": "jf-movie-multi",
            "auto_version": "true",
            "prefer_name": recorder.window_props["jellykodi.version_name"],
            "prefer_tier": recorder.window_props["jellykodi.version_tier"],
            "prefer_hdr": recorder.window_props["jellykodi.version_hdr"],
        }
    )
    assert len(recorder.dialogs) == dialogs_before, "sticky match must not prompt"
    li = recorder.resolved[-1]["listitem"]
    assert li.path.startswith(url_prefix)
    assert "MediaSourceId=ms-1080" in li.path, "sticky source must win"
    assert recorder.window_props["jellykodi.media_source_id"] == "ms-1080"

    # 3) ?source=<id> bypasses the dialog entirely.
    dialogs_before = len(recorder.dialogs)
    run_plugin({"mode": "play", "id": "jf-movie-multi", "source": "ms-1080"})
    assert len(recorder.dialogs) == dialogs_before, "source= must bypass the prompt"
    li = recorder.resolved[-1]["listitem"]
    assert li.path.startswith(url_prefix)
    assert "MediaSourceId=ms-1080" in li.path


# ------------------------------------------------------------------- Step 4


def test_cancelled_version_dialog_fails_the_play_resolve(
    fake_jellyfin, sidecar, recorder, run_plugin
):
    # Empty select_answers queue -> Dialog.select returns -1 (cancel).
    run_plugin({"mode": "play", "id": "jf-movie-multi"})

    assert len(recorder.dialogs) == 1
    assert recorder.dialogs[0]["type"] == "select"
    assert recorder.dialogs[0]["heading"] == "Choose Version"

    assert len(recorder.resolved) == 1
    resolved = recorder.resolved[0]
    assert resolved["handle"] == 42
    assert resolved["succeeded"] is False
    assert resolved["listitem"].path is None
    # A failed resolve writes nothing to the home window.
    assert recorder.window_props == {}
    # Cancelled version dialog answers the resolve handle once via
    # setResolvedUrl(False) — like every other failure exit in resolve_play;
    # ending the same directory handle as well would close it twice.
    assert recorder.end_of_directory == []


# ------------------------------------------------------------------- Step 5


def test_resume_prompt_choices_and_resume_semantics(
    fake_jellyfin, sidecar, recorder, run_plugin
):
    # Keep the version prompt out of the way (jf-movie-1080's PlaybackInfo
    # always carries the synthesized transcode source, which would trigger it).
    recorder.settings["version_prompt"] = "false"

    def dialogs():
        return [d for d in recorder.dialogs if d.get("heading") == "Resume"]

    # 1) resume_prompt="true" and resume > 0 -> "Resume" prompt with two entries.
    recorder.select_answers.append(0)
    run_plugin({"mode": "play", "id": "jf-movie-1080"})
    assert dialogs() == [
        {
            "type": "select",
            "heading": "Resume",
            "options": ["Resume from 20:34", "Play from beginning"],
        }
    ]
    li = recorder.resolved[-1]["listitem"]
    assert li.properties["StartOffset"] == "1234"  # choice 0: resume applied
    assert li.getVideoInfoTag().resume_point == (1234.0, 5400.0)

    # 2) choice 1 -> play from the beginning: StartOffset zero.
    recorder.select_answers.append(1)
    run_plugin({"mode": "play", "id": "jf-movie-1080"})
    assert len(dialogs()) == 2
    li = recorder.resolved[-1]["listitem"]
    assert li.properties["StartOffset"] == "0"
    assert li.getVideoInfoTag().resume_point == (0.0, 5400.0)

    # 3) resume_prompt="false" -> prompt suppressed and resume applied.
    recorder.settings["resume_prompt"] = "false"
    run_plugin({"mode": "play", "id": "jf-movie-1080"})
    assert len(dialogs()) == 2, "resume_prompt='false' must suppress the prompt"
    li = recorder.resolved[-1]["listitem"]
    assert li.properties["StartOffset"] == "1234"

    # 4) sys.argv[3] resume:true -> Kodi already prompted; resume applied
    #    without our prompt.
    recorder.settings["resume_prompt"] = "true"
    run_plugin({"mode": "play", "id": "jf-movie-1080"}, argv3="resume:true")
    assert len(dialogs()) == 2, "argv3 resume:true must skip the prompt"
    li = recorder.resolved[-1]["listitem"]
    assert li.properties["StartOffset"] == "1234"

    # 5) query resume=false (the Up Next / end-of-playback contract) -> starts
    #    at 0 without prompting.
    run_plugin({"mode": "play", "id": "jf-movie-1080", "resume": "false"})
    assert len(dialogs()) == 2, "resume=false must skip the prompt"
    li = recorder.resolved[-1]["listitem"]
    assert li.properties["StartOffset"] == "0"

    # 6) only the exact string "false" suppresses the prompt: any other value
    #    still prompts (default.py compares == "false").
    recorder.settings["resume_prompt"] = "0"
    recorder.select_answers.append(1)
    run_plugin({"mode": "play", "id": "jf-movie-1080"})
    assert len(dialogs()) == 3
    li = recorder.resolved[-1]["listitem"]
    assert li.properties["StartOffset"] == "0"

    # 7) argv3 "resume:false" is not special-cased (the shim checks for the
    #    substring "resume:true"), so the prompt still runs.
    recorder.settings["resume_prompt"] = "true"
    recorder.select_answers.append(0)
    run_plugin({"mode": "play", "id": "jf-movie-1080"}, argv3="resume:false")
    assert len(dialogs()) == 4
    li = recorder.resolved[-1]["listitem"]
    assert li.properties["StartOffset"] == "1234"


# ------------------------------------------------------------------- Step 6


def test_next_episode_context_emits_upnext_hex_payload(
    fake_jellyfin, sidecar, recorder, run_plugin
):
    recorder.settings["version_prompt"] = "false"
    run_plugin({"mode": "play", "id": "jf-ep-b"}, argv3="resume:true")

    payload = _decoded_upnext(recorder)
    assert set(payload) == {"current_episode", "next_episode", "play_url", "play_info"}

    current = payload["current_episode"]
    assert current["episodeid"] == "jf-ep-b"
    assert (current["season"], current["episode"]) == (1, 2)
    assert current["showtitle"] == "JF Show"
    assert current["playcount"] == 1
    assert current["runtime"] == 2520
    assert current["firstaired"] == "2024-02-05"

    nxt = payload["next_episode"]
    assert nxt["episodeid"] == "jf-ep-sib"
    assert (nxt["season"], nxt["episode"]) == (1, 3)
    assert nxt["showtitle"] == "JF Show"
    assert nxt["title"] == "JF Ep Sib"

    play_info = payload["play_info"]
    assert play_info == {
        "item_id": "jf-ep-sib",
        "auto_resume": False,
        "force_transcode": False,
        "prefer_name": "1080p AVC AAC",
        "prefer_tier": 1080,
        # Sticky prefs carry the CURRENT episode's chosen-version hdr label;
        # jf-ep-b's synthetic video stream models Dolby Vision metadata (task
        # 16 parity surface), so the label is "dolbyvision".
        "prefer_hdr": "dolbyvision",
        "account_key": "jf-server|u1",
    }
    # play_info.item_id is the item the payload's play_url resolves: the next
    # episode (default.py _upnext_payload_blob).
    play_url = urlsplit(payload["play_url"])
    assert (play_url.scheme, play_url.netloc) == ("plugin", "plugin.video.jellykodi")
    query = parse_qs(play_url.query, keep_blank_values=True)
    assert query == {
        "mode": ["play"],
        "id": ["jf-ep-sib"],
        "resume": ["false"],
        "auto_version": ["true"],
        "prefer_name": ["1080p AVC AAC"],
        "prefer_tier": ["1080"],
        "prefer_hdr": ["dolbyvision"],
        "account_key": ["jf-server|u1"],
    }
    assert play_info["item_id"] == query["id"][0] == nxt["episodeid"]
    # The currently resolved item is carried as current_episode/window props.
    assert recorder.window_props["jellykodi.item_id"] == "jf-ep-b"
    assert recorder.window_props["jellykodi.next_media_type"] == "Video"

    # No next episode -> the payload property is cleared, not left stale.
    run_plugin({"mode": "play", "id": "jf-movie-1080"}, argv3="resume:true")
    assert recorder.resolved[-1]["succeeded"] is True
    assert "jellykodi.upnext_payload" not in recorder.window_props
    assert "jellykodi.next_media_type" not in recorder.window_props


# ------------------------------------------------------------------- Step 7


def test_intro_segment_sets_intro_window_props(
    fake_jellyfin, sidecar, recorder, run_plugin
):
    recorder.settings["version_prompt"] = "false"

    run_plugin({"mode": "play", "id": "jf-ep-intro"})
    assert recorder.resolved[-1]["succeeded"] is True
    assert recorder.window_props["jellykodi.intro_start"] == "30"
    assert recorder.window_props["jellykodi.intro_end"] == "90"

    # An episode without MediaSegments reports zeroes.
    run_plugin({"mode": "play", "id": "jf-ep-a"})
    assert recorder.resolved[-1]["succeeded"] is True
    assert recorder.window_props["jellykodi.intro_start"] == "0"
    assert recorder.window_props["jellykodi.intro_end"] == "0"


# ------------------------------------------------------------------- Step 8


def test_upnext_art_included_only_when_image_tag_exists(
    fake_jellyfin, fake_admin, sidecar, recorder, run_plugin
):
    recorder.settings["version_prompt"] = "false"
    base = fake_jellyfin.base_url

    # 1) The fixture has no item under the episodes' SeriesId "jf-show-alt" and
    #    jf-ep-b carries no Primary ImageTag, so no art URLs are emitted.
    run_plugin({"mode": "play", "id": "jf-ep-b"}, argv3="resume:true")
    current = _decoded_upnext(recorder)["current_episode"]
    assert current["art"] == {}
    assert "tvshow.poster" not in current["art"]
    assert "tvshow.fanart" not in current["art"]
    assert "tvshow.clearlogo" not in current["art"]
    assert "thumb" not in current["art"]

    # 2) With the series item present AND carrying the ImageTags, the tagged
    #    series art keys appear while thumb stays omitted (jf-ep-b lacks Primary).
    fake_admin.mutate(
        "add_item",
        item={
            "Id": "jf-show-alt",
            "Type": "Series",
            "MediaType": "Unknown",
            "Name": "JF Show Alt",
            "SortName": "JF Show Alt",
            "SeriesId": "jf-show-alt",
            "ImageTags": {
                "Primary": "jf-img-alt-p",
                "Thumb": "jf-img-alt-t",
                "Logo": "jf-img-alt-l",
                "Art": "jf-img-alt-a",
            },
            "BackdropImageTags": ["jf-img-alt-b"],
            "UserData": {
                "Played": False,
                "PlayCount": 0,
                "PlaybackPositionTicks": 0,
                "LastPlayedDate": None,
                "IsFavorite": False,
            },
        },
    )
    run_plugin({"mode": "play", "id": "jf-ep-b"}, argv3="resume:true")
    current = _decoded_upnext(recorder)["current_episode"]
    assert current["art"] == {
        "tvshow.poster": f"{base}/Items/jf-show-alt/Images/Primary?maxWidth=600&quality=90&tag=jf-img-alt-p",
        "tvshow.fanart": f"{base}/Items/jf-show-alt/Images/Backdrop?maxWidth=1280&quality=90&tag=jf-img-alt-b",
        "tvshow.landscape": f"{base}/Items/jf-show-alt/Images/Thumb?maxWidth=800&quality=90&tag=jf-img-alt-t",
        "tvshow.clearart": f"{base}/Items/jf-show-alt/Images/Art?maxWidth=800&quality=90&tag=jf-img-alt-a",
        "tvshow.clearlogo": f"{base}/Items/jf-show-alt/Images/Logo?maxWidth=800&quality=90&tag=jf-img-alt-l",
    }


# ------------------------------------------------------------------- Step 9


def test_episode_unique_ids_merge_series_imdb_with_episode_provider_ids(
    fake_jellyfin, fake_admin, sidecar, recorder, run_plugin
):
    recorder.settings["version_prompt"] = "false"

    # The fixture episodes carry no ProviderIds and their SeriesId points at
    # "jf-show-alt"; add episode-level ids and a series item with an Imdb id
    # (add_item replaces same-id; reset by the fake_admin fixture).
    episode = fake_admin.item("jf-ep-b")
    episode["ProviderIds"] = {"Imdb": "tt0000003", "Tvdb": "300001", "Tmdb": "300002"}
    fake_admin.mutate("add_item", item=episode)
    fake_admin.mutate(
        "add_item",
        item={
            "Id": "jf-show-alt",
            "Type": "Series",
            "MediaType": "Unknown",
            "Name": "JF Show Alt",
            "SortName": "JF Show Alt",
            "SeriesId": "jf-show-alt",
            "ProviderIds": {"Imdb": "tt0000002", "Tvdb": "900001", "Tmdb": "900002"},
            "UserData": {
                "Played": False,
                "PlayCount": 0,
                "PlaybackPositionTicks": 0,
                "LastPlayedDate": None,
                "IsFavorite": False,
            },
        },
    )

    run_plugin({"mode": "play", "id": "jf-ep-b"}, argv3="resume:true")
    tag = recorder.resolved[-1]["listitem"].getVideoInfoTag()
    # Episode imdb is overridden by the series imdb; episode tvdb/tmdb stay,
    # and the series' own tvdb/tmdb never leak into the episode.
    assert tag.unique_ids == {"imdb": "tt0000002", "tvdb": "300001", "tmdb": "300002"}
    assert tag.default_unique_id == "imdb"

    # Malformed imdb ids survive normalization as lowercase, non-empty values
    # (jellyfin/types.rs normalize_imdb_id) and still become the default id.
    run_plugin({"mode": "play", "id": "jf-movie-multi", "source": "ms-1080"})
    tag = recorder.resolved[-1]["listitem"].getVideoInfoTag()
    assert tag.unique_ids == {"imdb": "tt-not-a-number", "tmdb": "100003"}
    assert tag.default_unique_id == "imdb"


# ------------------------------------------------------------------ Step 10


def test_transcode_only_fallback_and_direct_beats_transcode(
    fake_jellyfin, fake_admin, sidecar, recorder, run_plugin
):
    recorder.settings["version_prompt"] = "false"

    # 1) Mixed set: the fake's PlaybackInfo appends a transcode source with a
    #    HIGHER resolution than the direct one; the automatic choice must still
    #    pick the direct source.
    run_plugin({"mode": "play", "id": "jf-movie-1080"}, argv3="resume:true")
    li = recorder.resolved[-1]["listitem"]
    assert recorder.resolved[-1]["succeeded"] is True
    assert li.path == f"{fake_jellyfin.base_url}/Videos/jf-movie-1080/stream"
    assert "master.m3u8" not in li.path
    assert recorder.window_props["jellykodi.media_source_id"] == "jf-ms-movie-1080"

    # 2) Transcode-only fallback: once the source cannot direct-play, its
    #    TranscodingUrl is resolved instead.
    item = fake_admin.item("jf-movie-1080")
    source = item["MediaSources"][0]
    source["SupportsDirectPlay"] = False
    source["SupportsDirectStream"] = False
    source["DirectStreamUrl"] = None
    source["TranscodingUrl"] = (
        "/Videos/jf-movie-1080/master.m3u8?MediaSourceId=jf-ms-movie-1080"
        "&PlaySessionId=jf-ps-manual&VideoCodec=h264&AudioCodec=aac"
    )
    fake_admin.mutate("add_item", item=item)

    run_plugin(
        {"mode": "play", "id": "jf-movie-1080", "source": "jf-ms-movie-1080"},
        argv3="resume:true",
    )
    li = recorder.resolved[-1]["listitem"]
    assert recorder.resolved[-1]["succeeded"] is True
    assert li.path == fake_jellyfin.base_url + source["TranscodingUrl"]
    assert "master.m3u8" in li.path

    # With no direct source left, the automatic choice resolves a transcode
    # URL too (the synthesized transcode source outranks the 1080p one).
    run_plugin({"mode": "play", "id": "jf-movie-1080"}, argv3="resume:true")
    li = recorder.resolved[-1]["listitem"]
    assert recorder.resolved[-1]["succeeded"] is True
    assert "master.m3u8" in li.path
    assert "MediaSourceId=jf-movie-1080-transcode" in li.path
    assert not li.path.endswith("/stream")


def test_play_passes_vote_count_to_set_rating(
    fake_jellyfin, fake_admin, sidecar, recorder, run_plugin
):
    recorder.settings["version_prompt"] = "false"
    recorder.settings["resume_prompt"] = "false"
    item = fake_admin.item("jf-movie-1080")
    item["VoteCount"] = 4321
    fake_admin.mutate("add_item", item=item)

    run_plugin({"mode": "play", "id": "jf-movie-1080"}, argv3="resume:true")
    assert recorder.resolved[-1]["succeeded"] is True
    tag = recorder.resolved[-1]["listitem"].getVideoInfoTag()
    assert tag.rating == 7.4
    assert tag.rating_votes == 4321
