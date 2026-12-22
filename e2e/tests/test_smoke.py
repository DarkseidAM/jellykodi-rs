def test_repo_layout(repo_root):
    assert (repo_root / "Cargo.toml").is_file()
    assert (repo_root / "plugin.video.jellykodi" / "default.py").is_file()

import asyncio, json, urllib.request, urllib.error
from e2e.fakejellyfin.app import start_fake
from e2e.fixtures.library import build_library

def _get(url):
    with urllib.request.urlopen(url) as r:
        return json.loads(r.read())

def test_fake_serves_media_browser_auth_and_items():
    async def run():
        fake = await start_fake(build_library())
        try:
            info = _get(fake.base_url + "/System/Info/Public")
            assert info["Version"].startswith("12.")
            page = _get(fake.base_url + "/Users/u1/Items?Recursive=true&IncludeItemTypes=Movie&StartIndex=0&Limit=10&EnableTotalRecordCount=true")
            assert page["TotalRecordCount"] >= 3
            assert all(i["Type"] == "Movie" for i in page["Items"])
            latest = _get(fake.base_url + "/Users/u1/Items/Latest?Limit=5&GroupItems=false")
            assert isinstance(latest, list)
        finally:
            await fake.close()
    asyncio.run(run())

def test_fake_rejects_non_media_browser_auth():
    async def run():
        fake = await start_fake(build_library())
        try:
            req = urllib.request.Request(fake.base_url + "/System/Info/Public")
            req.add_header("Authorization", 'X-Emby-Token abc')
            try:
                urllib.request.urlopen(req)
                raise AssertionError("expected 401")
            except urllib.error.HTTPError as e:
                assert e.code == 401
                e.close()
        finally:
            await fake.close()
    asyncio.run(run())

def test_fake_token_parameter_is_not_matched_as_a_suffix():
    async def run():
        fake = await start_fake(build_library())
        try:
            # `X-Emby-Token` must not satisfy the required `Token` parameter.
            req = urllib.request.Request(fake.base_url + "/System/Info/Public")
            req.add_header("Authorization", 'MediaBrowser Client="x", X-Emby-Token="abc"')
            try:
                urllib.request.urlopen(req)
                raise AssertionError("expected 401")
            except urllib.error.HTTPError as e:
                assert e.code == 401
                e.close()

            req = urllib.request.Request(fake.base_url + "/System/Info/Public")
            req.add_header("Authorization", 'MediaBrowser Client="x", Token="abc"')
            with urllib.request.urlopen(req) as r:
                assert r.status == 200
        finally:
            await fake.close()
    asyncio.run(run())


def test_fake_admin_ws_rejects_non_object_json_with_400():
    async def run():
        fake = await start_fake(build_library())
        try:
            req = urllib.request.Request(
                fake.base_url + "/__admin/ws",
                data=b"[]",
                headers={"Content-Type": "application/json"},
                method="POST",
            )
            try:
                urllib.request.urlopen(req)
                raise AssertionError("expected 400")
            except urllib.error.HTTPError as e:
                assert e.code == 400
                e.close()
        finally:
            await fake.close()
    asyncio.run(run())


def test_fake_played_percentage_tracks_position_changes():
    async def run():
        library = build_library()
        fake = await start_fake(library)
        try:
            runtime = int(library.item("jf-ep-sib")["RunTimeTicks"])
            library.mutate("set_position_ticks", id="jf-ep-sib", ticks=runtime // 4)
            assert library.item("jf-ep-sib")["UserData"]["PlayedPercentage"] == 25

            # set_played resets the position; the derived field must follow it.
            library.mutate("set_played", id="jf-ep-sib", played=True)
            data = library.item("jf-ep-sib")["UserData"]
            assert data["PlaybackPositionTicks"] == 0
            assert data["PlayedPercentage"] == 0
        finally:
            await fake.close()
    asyncio.run(run())


def test_fault_gate_generation_is_stable_across_one_request():
    from e2e.fakejellyfin.faults import FaultModel

    async def run():
        model = FaultModel()
        model.set("/Users", gate=True)
        model.set("/Items", gate=True)
        faults, generation = model.matching_snapshot("/Users/u1/Items")
        assert sum(1 for f in faults if f.gate) == 2

        # Clear the original faults, then arm an unrelated gate before the
        # request walks its second match. Both waits use the captured
        # generation, so the request is released.
        model.clear()
        model.set("/Shows", gate=True)
        await asyncio.wait_for(model.wait_for_generation(generation), timeout=1.0)
        await asyncio.wait_for(model.wait_for_generation(generation), timeout=1.0)
        model.clear()

    asyncio.run(run())


def test_fake_next_up_uses_the_seasons_series_identity():
    async def run():
        library = build_library()
        fake = await start_fake(library)
        try:
            # jf-ep-sib (S1E3) is played, so the next unplayed episode in the
            # in-progress series is the new S1E4. It carries only ParentId (no
            # SeriesId), matching the fixture's season/SeriesId mismatch.
            library.mutate("set_played", id="jf-ep-sib", played=True)
            library.mutate("add_item", item={
                "Id": "jf-ep-s1e4",
                "Type": "Episode",
                "MediaType": "Video",
                "Name": "JF Ep S1E4",
                "ParentId": "jf-s1",
                "ParentIndexNumber": 1,
                "IndexNumber": 4,
                "RunTimeTicks": 3_600 * 10_000_000,
                "UserData": {"Played": False, "PlaybackPositionTicks": 0},
            })
            ids = [i["Id"] for i in _get(fake.base_url + "/Shows/NextUp")["Items"]]
            assert "jf-ep-s1e4" in ids, ids
        finally:
            await fake.close()
    asyncio.run(run())


def test_fault_gate_releases_waiters_even_when_rearmed():
    from e2e.fakejellyfin.faults import FaultModel

    async def run():
        model = FaultModel()
        model.set("/Items", gate=True)
        waiter = asyncio.create_task(model.wait_gate())
        await asyncio.sleep(0.05)
        assert not waiter.done()

        # Release, then arm a new gate before the waiter's next poll: the
        # waiter captured before the clear must still return.
        model.clear()
        model.set("/Items", gate=True)
        await asyncio.wait_for(waiter, timeout=1.0)
        model.clear()

    asyncio.run(run())


def test_fake_next_up_stays_within_the_in_progress_series():
    async def run():
        library = build_library()
        fake = await start_fake(library)
        try:
            # A same-numbered slot in another series sorts before jf-ep-sib by
            # id; NextUp must still follow jf-ep-b within its own series.
            library.mutate("add_item", item={
                "Id": "jf-ep-other",
                "Type": "Episode",
                "MediaType": "Video",
                "Name": "JF Ep Other",
                "SeriesId": "jf-show-other",
                "ParentIndexNumber": 1,
                "IndexNumber": 3,
                "RunTimeTicks": 3_600 * 10_000_000,
                "UserData": {"Played": False, "PlaybackPositionTicks": 0},
            })
            ids = [i["Id"] for i in _get(fake.base_url + "/Shows/NextUp")["Items"]]
            assert "jf-ep-sib" in ids, ids
            assert "jf-ep-other" not in ids, ids
        finally:
            await fake.close()
    asyncio.run(run())


def test_fake_next_up_emits_last_played_date_string():
    async def run():
        library = build_library()
        fake = await start_fake(library)
        try:
            # Real JF 12 serializes UserData.LastPlayedDate (a string) on NextUp
            # items with play history; the fake must model that leaf too or the
            # live-parity shape check fails on Items[].UserData.LastPlayedDate:str.
            items = _get(fake.base_url + "/Shows/NextUp")["Items"]
            assert items, "expected at least one NextUp item"
            for item in items:
                value = item["UserData"].get("LastPlayedDate")
                assert isinstance(value, str) and value, item["Id"]
        finally:
            await fake.close()
    asyncio.run(run())


def test_fake_next_up_enable_resumable_has_observable_effect():
    async def run():
        library = build_library()
        fake = await start_fake(library)
        try:
            # Make the NextUp candidate after in-progress jf-ep-b resumable.
            library.mutate("set_position_ticks", id="jf-ep-sib", ticks=1_000_000_000)
            default = _get(fake.base_url + "/Shows/NextUp")
            assert [i["Id"] for i in default["Items"]] == ["jf-ep-sib"]
            excluded = _get(fake.base_url + "/Shows/NextUp?EnableResumable=false")
            assert "jf-ep-sib" not in [i["Id"] for i in excluded["Items"]]
        finally:
            await fake.close()
    asyncio.run(run())


def test_fake_next_up_userdata_serializes_last_played_date():
    async def run():
        fake = await start_fake(build_library())
        try:
            # Issue #24: a NextUp item with play history carries a string stamp
            # on the real server; a null/missing value would surface as
            # Items[].UserData.LastPlayedDate:NoneType and fail live parity.
            items = _get(fake.base_url + "/Shows/NextUp?EnableResumable=false")["Items"]
            assert items, "expected at least one NextUp item"
            for item in items:
                value = item["UserData"].get("LastPlayedDate")
                assert isinstance(value, str) and value, item["Id"]
        finally:
            await fake.close()
    asyncio.run(run())


def test_sidecar_starts_and_reports_status(sidecar, ipc):
    st = ipc("STATUS")
    assert st["online"] is True
    assert st["server"] == sidecar.server_url
    assert st["jellyfin_api"].startswith("12")
    assert st["syncing"] in (True, False)
    assert set(st) >= {"online","syncing","last_error","last_full_sync","library_items",
                       "library_gen","widget_gen","needs_restart","sync_progress","server",
                       "jellyfin_api","pid","uptime_secs"}

def test_unknown_command_returns_error_shape(ipc):
    assert ipc("NOPE") == {"error": "unknown command: NOPE"}

def test_every_documented_command_is_dispatched(ipc):
    # Regression guard: the shim-facing command families must stay routable
    # over the live daemon + fake. STATUS, PRIME_WIDGETS, REFRESH_WIDGETS,
    # PLAY and EVENT round-trips over this same socket are pinned by
    # test_sidecar_starts_and_reports_status, test_widget_render_produces_directory_items,
    # test_context.py, test_widgets.py and test_resilience.py.
    for cmd in ("PLAYED jf-movie-1080", "FAVORITE jf-movie-1080", "HELLO 1234", "RESYNC",
                "SEARCH jf", "BROWSE jf-boxset", "NEXT jf-ep-b jf-show"):
        reply = ipc(cmd)
        assert "error" not in reply, (cmd, reply)
    widget = ipc("WIDGET continue_watching")
    assert isinstance(widget, list), widget

def test_widget_render_produces_directory_items(kodi_home, sidecar, recorder, run_plugin):
    sidecar.send("PRIME_WIDGETS", timeout=90)
    run_plugin({"mode": "widget", "type": "recently_added_movies"})
    assert recorder.content
    assert recorder.end_of_directory, "endOfDirectory not called"
    assert recorder.directory_items, "no items rendered"
    for url, item, is_folder in recorder.directory_items:
        assert url.startswith("plugin://plugin.video.jellykodi/")
        assert item.path is None, "directory items must not carry path="
