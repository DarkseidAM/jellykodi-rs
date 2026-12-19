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
