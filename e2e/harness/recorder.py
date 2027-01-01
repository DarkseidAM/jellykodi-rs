"""Behaviour recorders for headless addon runs.

Plain lists/dicts/deques — deliberately NOT unittest.mock — so tests assert
what the addon actually did (items rendered, dialogs shown, settings read)
rather than mock call shapes.
"""

from __future__ import annotations

import collections

# Defaults parsed from plugin.video.jellykodi/resources/settings.xml. Kodi
# settings are strings: the shim compares == "true" / != "false" / == "false",
# so every value here (and every test override) must be a str.
DEFAULT_SETTINGS = {
    "server_url": "https://jellyfin.example.com",
    "user_id": "",
    "access_token": "",
    "device_id": "jellykodi-coreelec",
    "intro_skip": "true",
    "play_next": "true",
    "resume_prompt": "true",
    "version_prompt": "true",
}

# Defaults for xbmc.getCondVisibility, table-driven off the recorder so tests
# can override per case. The harness simulates the home screen: no media
# window is open, and service.upnext is installed.
DEFAULT_COND_VALUES = {
    "Window.IsMedia": False,
    "Window.IsVisible(home)": True,
    "System.HasAddon(service.upnext)": True,
}


class KodiRecorder:
    """Collects the behaviour of one headless addon invocation.

    `kodi_home` is exposed because the stub modules are wired to it
    (kodi_stubs.configure(kodi_home=recorder.kodi_home, recorder=recorder)).
    """

    def __init__(self, kodi_home):
        self.kodi_home = kodi_home
        # LIVE dict backing xbmcgui.Window(10000) — cleared in place by
        # reset() so Window handles built earlier keep pointing at it.
        self.window_props = {}
        self.reset()

    def reset(self) -> None:
        """Clear every collector and restore settings/cond defaults."""
        self.logs = []               # (level, message) tuples
        self.builtins = []           # executebuiltin command strings
        self.jsonrpc = []            # parsed executeJSONRPC payloads (raw on parse error)
        self.notifications = []      # {"heading", "message", "icon", "time", "sound"}
        self.dialogs = []            # {"type": "select"/"ok", "heading", ...}
        self.directory_items = []    # (url, listitem, is_folder) triples verbatim
        self.end_of_directory = []   # {"handle", "succeeded", "updateListing", "cacheToDisc"}
        self.resolved = []           # {"handle", "succeeded", "listitem"}
        self.content = []            # {"handle", "content"}
        self.sort_methods = []       # {"handle", "method"}
        self.list_items = []         # every xbmcgui.ListItem constructed
        self.player_calls = []       # {"method", "args", "result"} from xbmc.Player
        self.cond_visibility = []    # {"cond", "value"} from getCondVisibility
        self.select_answers = collections.deque()  # Dialog.select answers (default -1)
        self.yesno_answers = collections.deque()   # Dialog.yesno answers (default False)
        self.keyboard_text = None    # Keyboard answer; None means cancelled
        self.keyboard_answers = collections.deque()  # queued sequential Keyboard answers
        self.keyboard_inputs = []    # {"heading", "default", "hidden"} records
        self.progress_events = []    # DialogProgress create/update/close records
        self.progress_cancel = False
        # Scripted xbmc.Player return values (method name -> value). Empty means
        # the stub defaults (Task 10 drives getTime/getTotalTime/isPlayingVideo
        # per test, so service callbacks see scripted positions).
        self.player_values = {}
        self.settings = dict(DEFAULT_SETTINGS)      # Kodi string settings
        self.cond_values = dict(DEFAULT_COND_VALUES)  # getCondVisibility table
        self.window_props.clear()

    def builtin_calls(self, prefix: str = ""):
        """Recorded executebuiltin commands starting with `prefix`."""
        return [cmd for cmd in self.builtins if cmd.startswith(prefix)]

    def notifications_for(self, heading: str):
        """Recorded Dialog.notification calls with the given heading."""
        return [n for n in self.notifications if n.get("heading") == heading]
