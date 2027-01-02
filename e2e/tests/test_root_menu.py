"""Root browse menu and paged hub browsing (issue #57).

Runs the real plugin shim against the daemon + fake Jellyfin and exercises
the root menu, libraries/favorites submenus, and paged browse routes.
"""

from __future__ import annotations

import json
import socket
import threading
import urllib.request
from urllib.parse import parse_qs, urlsplit

import pytest


def _admin(base_url: str, path: str, body: dict):
    request = urllib.request.Request(
        base_url.rstrip("/") + path,
        data=json.dumps(body).encode("utf-8"),
        method="POST",
        headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(request, timeout=10) as response:
        return json.loads(response.read() or b"null")


def _add_second_boxset(fake_jellyfin):
    _admin(fake_jellyfin.base_url, "/__admin/mutate", {
        "op": "add_item",
        "item": {
            "Id": "jf-boxset-2",
            "Type": "BoxSet",
            "MediaType": "Unknown",
            "Name": "JF Boxed Set 2",
            "SortName": "JF Boxed Set 2",
            "Overview": "Synthetic second boxed set.",
            "ParentId": "jf-lib-boxsets",
            "IsFolder": True,
            "UserData": {
                "Played": False,
                "PlayCount": 0,
                "PlaybackPositionTicks": 0,
                "LastPlayedDate": None,
                "IsFavorite": False,
            },
            "People": [],
            "Studios": [],
            "LinkedChildren": [],
        },
    })


@pytest.fixture(autouse=True)
def _pristine_fake(fake_jellyfin):
    _admin(fake_jellyfin.base_url, "/__admin/reset", {})
    yield
    _admin(fake_jellyfin.base_url, "/__admin/reset", {})


def _query(url: str) -> dict:
    return parse_qs(urlsplit(url).query)


def _labels(recorder) -> list[str]:
    return [li.label for _url, li, _folder in recorder.directory_items]


def _urls(recorder) -> list[str]:
    return [url for url, _li, _folder in recorder.directory_items]


def test_root_menu_lists_libraries_and_static_entries(sidecar, recorder, run_plugin):
    run_plugin({})

    assert recorder.end_of_directory[-1]["succeeded"] is True
    assert _labels(recorder) == [
        "JF Movies",
        "JF TV Shows",
        "JF Collections",
        "All Collections",
        "Favorites",
        "Recently Added",
        "Continue Watching",
        "Next Up",
        "Search",
    ]
    entries = {li.label: (url, li, folder) for url, li, folder in recorder.directory_items}
    assert entries["JF Movies"][2] is True
    assert _query(entries["JF Movies"][0]) == {
        "mode": ["browse"],
        "type": ["library"],
        "id": ["jf-lib-movies"],
    }
    assert _query(entries["All Collections"][0]) == {
        "mode": ["browse"],
        "type": ["collections"],
    }
    assert _query(entries["Favorites"][0]) == {
        "mode": ["menu"],
        "menu": ["favorites"],
    }
    assert _query(entries["Recently Added"][0]) == {
        "mode": ["widget"],
        "type": ["recent_all"],
    }
    assert _query(entries["Continue Watching"][0]) == {
        "mode": ["widget"],
        "type": ["continue_watching"],
    }
    assert _query(entries["Next Up"][0]) == {
        "mode": ["widget"],
        "type": ["next_up"],
    }
    assert _query(entries["Search"][0]) == {"mode": ["search"]}


@pytest.mark.parametrize("query", [{"mode": "root"}, {"mode": "menu"}])
def test_root_menu_accepts_explicit_modes(sidecar, recorder, run_plugin, query):
    run_plugin(query)

    labels = _labels(recorder)
    assert labels[:3] == ["JF Movies", "JF TV Shows", "JF Collections"]
    assert labels[-1] == "Search"


def test_favorites_menu_lists_kinds(sidecar, recorder, run_plugin):
    run_plugin({"mode": "menu", "menu": "favorites"})

    assert _labels(recorder) == ["All", "Movies", "Shows", "Collections"]
    queries = [_query(url) for url in _urls(recorder)]
    assert all(q["mode"] == ["browse"] and q["type"] == ["favorites"] for q in queries)
    assert [q["kind"][0] for q in queries] == ["all", "movies", "shows", "collections"]


def test_browse_collections_paginates(sidecar, fake_jellyfin, ipc, recorder, run_plugin):
    exact = ipc("BROWSE collections 0 1")
    assert [item["title"] for item in exact] == ["JF Boxed Set"]

    _add_second_boxset(fake_jellyfin)
    first = ipc("BROWSE collections 0 1")
    assert [item["title"] for item in first] == ["JF Boxed Set", "Next page"]
    assert first[1]["is_folder"] is True
    assert first[1]["is_playable"] is False
    query = _query(first[1]["plugin_url"])
    assert query == {
        "mode": ["browse"],
        "type": ["collections"],
        "start": ["1"],
        "limit": ["1"],
    }

    recorder.reset()
    run_plugin({key: values[0] for key, values in query.items()})
    assert _labels(recorder) == ["JF Boxed Set 2"]
    assert all(_query(url) != query for url in _urls(recorder))


def test_root_browse_collections_route_renders_next_page(
    sidecar, fake_jellyfin, recorder, run_plugin
):
    _add_second_boxset(fake_jellyfin)
    run_plugin({"mode": "browse", "type": "collections", "limit": "1"})

    assert recorder.end_of_directory[-1]["succeeded"] is True
    assert recorder.directory_items[0][1].label == "JF Boxed Set"
    next_url, next_li, is_folder = recorder.directory_items[-1]
    assert next_li.label == "Next page"
    assert is_folder is True
    assert _query(next_url)["type"] == ["collections"]
    assert _query(next_url)["start"] == ["1"]


def test_root_browse_library_lists_library_items(sidecar, recorder, run_plugin):
    run_plugin({"mode": "browse", "type": "library", "id": "jf-lib-movies"})

    labels = _labels(recorder)
    assert "JF Sample Movie 1080" in labels
    assert "JF Sample Movie 2160" in labels
    assert "JF Sample Movie Multi" in labels
    assert all("JF Show" not in label for label in labels)
    assert all("Next page" not in label for label in labels)

    recorder.reset()
    run_plugin({"mode": "browse", "type": "library", "id": "jf-lib-tv"})
    assert _labels(recorder) == ["JF Show"]


def test_root_browse_favorites_kinds(sidecar, fake_jellyfin, recorder, run_plugin):
    for item_id in ("jf-show", "jf-boxset"):
        _admin(fake_jellyfin.base_url, "/__admin/mutate", {
            "op": "set_favorite",
            "id": item_id,
            "favorite": True,
        })

    run_plugin({"mode": "browse", "type": "favorites", "kind": "movies"})
    assert _labels(recorder) == ["JF Sample Movie Multi"]

    recorder.reset()
    run_plugin({"mode": "browse", "type": "favorites", "kind": "shows"})
    assert _labels(recorder) == ["JF Show"]

    recorder.reset()
    run_plugin({"mode": "browse", "type": "favorites", "kind": "collections"})
    assert _labels(recorder) == ["JF Boxed Set"]

    recorder.reset()
    run_plugin({"mode": "browse", "type": "favorites", "kind": "all"})
    assert set(_labels(recorder)) == {"JF Sample Movie Multi", "JF Show", "JF Boxed Set"}


def test_root_menu_reports_library_discovery_failure_and_retry(
    sidecar, fake_jellyfin, recorder, run_plugin
):
    _admin(fake_jellyfin.base_url, "/__admin/fault", {
        "path_needle": "/Views",
        "status": 503,
    })
    run_plugin({})

    labels = _labels(recorder)
    assert labels[0] == "Libraries unavailable (retry)"
    assert "All Collections" in labels
    joined_logs = "\n".join(str(entry) for entry in recorder.logs)
    assert "library discovery failed" in joined_logs
    assert "injected fault" not in joined_logs
    assert fake_jellyfin.base_url not in joined_logs
    retry = next(
        url for url, li, _folder in recorder.directory_items
        if li.label == "Libraries unavailable (retry)"
    )
    retry_query = {key: values[0] for key, values in _query(retry).items()}
    assert retry_query == {"mode": "menu", "menu": "root"}

    _admin(fake_jellyfin.base_url, "/__admin/faults/clear", {})
    recorder.reset()
    run_plugin(retry_query)
    recovered = _labels(recorder)
    assert recovered[:3] == ["JF Movies", "JF TV Shows", "JF Collections"]
    assert "Libraries unavailable (retry)" not in recovered


def test_library_discovery_timeout_logs_timeout_category(
    kodi_home, recorder, run_plugin
):
    from e2e.harness.addon import load_addon_module

    sock_path = kodi_home.profile / "jellykodi.sock"
    server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    server.bind(str(sock_path))
    server.listen(2)
    accepted = threading.Event()
    hold = threading.Event()
    conns = []

    def accept_loop():
        for _ in range(2):
            conn, _ = server.accept()
            conns.append(conn)
        accepted.set()
        hold.wait(5)
        for conn in conns:
            conn.close()

    thread = threading.Thread(target=accept_loop, daemon=True)
    thread.start()
    try:
        module = load_addon_module(
            "default", kodi_home.addon_dir, ["default.py"], recorder
        )
        module.HANDLE = 9
        real_ipc = module.ipc_call
        with pytest.raises(TimeoutError):
            real_ipc("LIBRARIES", timeout=0.05, wait_daemon=0.0)

        def short_ipc(command, timeout=25.0, wait_daemon=45.0):
            return real_ipc(command, timeout=0.05, wait_daemon=0.0)

        module.ipc_call = short_ipc
        module.render_menu()
        assert accepted.wait(2)
        assert _labels(recorder)[0] == "Libraries unavailable (retry)"
        assert any(
            "library discovery failed: timeout" in str(entry)
            for entry in recorder.logs
        )
    finally:
        hold.set()
        server.close()
        thread.join(2)


def test_root_menu_with_empty_library_list_has_no_retry(
    sidecar, fake_jellyfin, recorder, run_plugin
):
    for view_id in ("jf-lib-movies", "jf-lib-tv", "jf-lib-boxsets", "jf-lib-music"):
        _admin(fake_jellyfin.base_url, "/__admin/mutate", {
            "op": "remove_item",
            "id": view_id,
        })
    run_plugin({})
    labels = _labels(recorder)
    assert labels == [
        "All Collections",
        "Favorites",
        "Recently Added",
        "Continue Watching",
        "Next Up",
        "Search",
    ]
    assert "Libraries unavailable (retry)" not in labels
    assert not any(
        "library discovery failed" in str(entry) for entry in recorder.logs
    )
