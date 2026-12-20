"""Task 11 — context-menu flows (brief Step 9).

Loads the real plugin.video.jellykodi/context.py headless (``sys.listitem``
carrying a jellykodi plugin URL with ``id=``) against the recording xbmc*
stubs and the real jellykodi-rs daemon, and asserts the observable
context-menu contract: the registered menu entries and their IPC dispatch
("Play version...", "Mark watched", "Add favorite"), the cancel path, the
``{"error": ...}`` -> RuntimeError + error-notification path, and
fragmented-reply parsing.  The shim's IPC bytes are captured with Task 10's
WireSpy seam (every byte still travels the real Unix socket).

One test function per the brief (six flows inside).
"""

from __future__ import annotations

import socket
import urllib.request

import pytest

from e2e.harness.addon import WireSpy, _SpyConnection, load_addon_module
from e2e.harness.ipc import ipc_send
from e2e.harness.sidecar import ensure_binary


def _reset_fake(base_url: str) -> None:
    request = urllib.request.Request(
        base_url + "/__admin/reset",
        data=b"{}",
        method="POST",
        headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(request, timeout=10) as response:
        response.read()


@pytest.fixture(autouse=True)
def _pristine_fake(fake_jellyfin):
    """Reset the shared session fake around every test in this module.

    The fake is session-scoped and shared across files; the context flows
    mutate library state (PLAYED/FAVORITE), so this module always starts and
    ends from the pristine fixture (reset also clears any injected faults)."""
    _reset_fake(fake_jellyfin.base_url)
    yield
    _reset_fake(fake_jellyfin.base_url)


@pytest.fixture()
def addon_dir(repo_root, kodi_home):
    """The addon layout the loader execs from (context.py, default.py, ...)."""
    kodi_home.install_addon(repo_root, ensure_binary(repo_root))
    return kodi_home.addon_dir


# ------------------------------------------------------------------- helpers


class _FakeListItem:
    """sys.listitem for context.py: only getPath() exists there."""

    def __init__(self, path: str):
        self._path = path

    def getPath(self) -> str:
        return self._path


class _FragmentConnection(_SpyConnection):
    """_SpyConnection whose recv() hands the reply back in tiny chunks."""

    def __init__(self, conn, wire, chunk: int = 2):
        super().__init__(conn, wire)
        self._chunk = chunk
        self._pending = b""

    def recv(self, n):
        if not self._pending:
            self._pending = self._conn.recv(n)
            self._wire.append(("recv", bytes(self._pending)))
        part, self._pending = self._pending[: self._chunk], self._pending[self._chunk:]
        return part


class _FragmentSpy(WireSpy):
    """WireSpy that fragments every read-side reply."""

    def socket(self, *args, **kwargs):
        return _FragmentConnection(self._real.socket(*args, **kwargs), self._wire)


def _run_context(addon_dir, recorder, listitem, wire, selects, fragment=False):
    """One headless context.py run with queued Dialog.select answers."""
    recorder.reset()
    for answer in selects:
        recorder.select_answers.append(answer)
    module = load_addon_module("context", addon_dir, ["context.py"], recorder, listitem=listitem)
    module.socket = (_FragmentSpy if fragment else WireSpy)(socket, wire)
    module.main()
    return module


MENU_OPTIONS = ["Play version...", "Mark watched", "Add favorite"]


def test_context_menu_flows(repo_root, sidecar, recorder, addon_dir):
    item_url = "plugin://plugin.video.jellykodi/?mode=play&id=jf-movie-multi"

    # The daemon's version list for jf-movie-multi: index 1 is the 1080p
    # version (same ordering test_playback_resolve pins for the play prompt).
    probe = ipc_send(sidecar.socket_path, "PLAY jf-movie-multi", timeout=30)
    versions = probe["available_sources"]
    assert [v["id"] for v in versions][:2] == ["ms-2160", "ms-1080"]
    chosen = versions[1]["id"]
    assert versions[1]["name"] == "1080p AVC TrueHD Atmos"

    # -- Flow 1: "Play version..." with the queued version answer 1.  The
    # menu dialog itself is index 0 of the same FIFO queue; picking the
    # version dispatches the play as `PLAY <id> <source>` (the probe is
    # `PLAY <id>`; the chosen <source> rides the dispatched plugin URL, which
    # default.py's play mode sends as `PLAY <id> <source>`).
    wire = []
    _run_context(addon_dir, recorder, _FakeListItem(item_url), wire, selects=[0, 1])
    assert ("send", b"PLAY jf-movie-multi\n") in wire  # the version probe
    assert recorder.dialogs[0] == {
        "type": "select",
        "heading": "JellyKodi",
        "options": MENU_OPTIONS,
    }
    assert recorder.dialogs[1]["heading"] == "Choose Version"
    assert recorder.dialogs[1]["options"][1] == "1080p AVC TrueHD Atmos"
    play_calls = [c for c in recorder.player_calls if c["method"] == "play"]
    assert len(play_calls) == 1
    play_url = play_calls[0]["args"][0]
    assert play_url == f"plugin://plugin.video.jellykodi/?mode=play&id=jf-movie-multi&source={chosen}"

    # Follow the dispatched URL through default.py's play mode (the menu's
    # play path): the resolve sends PLAY <id> <source> to the daemon.
    wire2 = []
    query = play_url.split("?", 1)[1]
    module = load_addon_module(
        "default",
        addon_dir,
        ["plugin://plugin.video.jellykodi", "42", "?" + query, ""],
        recorder,
    )
    module.socket = WireSpy(socket, wire2)
    module.main()
    assert ("send", f"PLAY jf-movie-multi {chosen}\n".encode()) in wire2
    assert recorder.resolved[-1]["succeeded"] is True

    # -- Flow 2: a cancelled select sends nothing.
    wire = []
    _run_context(addon_dir, recorder, _FakeListItem(item_url), wire, selects=[-1])
    assert wire == []
    assert recorder.player_calls == []
    assert recorder.notifications == []
    assert recorder.dialogs == [{"type": "select", "heading": "JellyKodi", "options": MENU_OPTIONS}]
    # The addon's context menu registration drives the same entry.
    addon_xml = (repo_root / "plugin.video.jellykodi" / "addon.xml").read_text(encoding="utf-8")
    assert '<extension point="kodi.context.item">' in addon_xml
    assert '<item library="context.py">' in addon_xml
    assert "<visible>String.Contains(ListItem.Path,plugin.video.jellykodi)</visible>" in addon_xml

    # -- Flow 3: "Mark watched" sends PLAYED <id>.
    wire = []
    _run_context(
        addon_dir,
        recorder,
        _FakeListItem("plugin://plugin.video.jellykodi/?mode=play&id=jf-movie-1080"),
        wire,
        selects=[1],
    )
    assert ("send", b"PLAYED jf-movie-1080\n") in wire
    notes = recorder.notifications_for("JellyKodi")
    assert len(notes) == 1
    assert notes[0]["message"] == "Marked watched"
    assert notes[0]["icon"] == "info"

    # -- Flow 4: "Add favorite" sends FAVORITE <id>.
    wire = []
    _run_context(
        addon_dir,
        recorder,
        _FakeListItem("plugin://plugin.video.jellykodi/?mode=play&id=jf-movie-1080"),
        wire,
        selects=[2],
    )
    assert ("send", b"FAVORITE jf-movie-1080\n") in wire
    notes = recorder.notifications_for("JellyKodi")
    assert len(notes) == 1
    assert notes[0]["message"] == "Favorite updated"
    assert notes[0]["icon"] == "info"

    # -- Flow 5: a {"error": ...} reply raises RuntimeError and records an
    # error notification (unknown id -> the daemon's 404 reply).
    wire = []
    module = _run_context(
        addon_dir,
        recorder,
        _FakeListItem("plugin://plugin.video.jellykodi/?mode=play&id=jf-bogus"),
        wire,
        selects=[1],
    )
    assert ("send", b"PLAYED jf-bogus\n") in wire
    notes = recorder.notifications_for("JellyKodi")
    assert len(notes) == 1
    assert notes[0]["icon"] == "error"
    with pytest.raises(RuntimeError) as excinfo:
        module._ipc("PLAYED jf-bogus")
    assert notes[0]["message"] == str(excinfo.value)
    assert str(excinfo.value).startswith("jellyfin api:")

    # -- Flow 6: a fragmented reply (the read side returns it in chunks)
    # still parses — without the chunk assembly this would raise RuntimeError
    # and record the error notification instead.
    wire = []
    _run_context(
        addon_dir,
        recorder,
        _FakeListItem("plugin://plugin.video.jellykodi/?mode=play&id=jf-movie-1080"),
        wire,
        selects=[1],
        fragment=True,
    )
    assert ("send", b"PLAYED jf-movie-1080\n") in wire
    notes = recorder.notifications_for("JellyKodi")
    assert len(notes) == 1
    assert notes[0]["message"] == "Marked watched"
    assert notes[0]["icon"] == "info"
