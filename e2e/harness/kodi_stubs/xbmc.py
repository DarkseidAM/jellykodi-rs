"""Fake xbmc — logging, builtins, JSON-RPC, Keyboard, Player, Monitor, streams.

`Player` and `Monitor` are plain subclassable classes (service.py subclasses
both). `Monitor.abortRequested()` reads a threading.Event and
`waitForAbort(t)` waits up to t (interruptible) and returns the abort state —
Task 10's ServiceRunner drives shutdown through `monitor.abort_event`.
"""

import json
import threading

from . import get_recorder

LOGDEBUG = 0
LOGINFO = 1
LOGWARNING = 3
LOGERROR = 4


def log(msg, level=LOGDEBUG):
    get_recorder().logs.append((level, str(msg)))


def executebuiltin(cmd):
    get_recorder().builtins.append(str(cmd))


def getCondVisibility(cond):
    """Table-driven off recorder.cond_values (default False for unknown conds)."""
    rec = get_recorder()
    value = bool(rec.cond_values.get(cond, False))
    rec.cond_visibility.append({"cond": cond, "value": value})
    return value


def executeJSONRPC(payload):
    """Parse + record the request; the stub always answers with OK."""
    rec = get_recorder()
    try:
        rec.jsonrpc.append(json.loads(payload))
    except (TypeError, ValueError):
        rec.jsonrpc.append(payload)
    return '{"result":"OK"}'


class Keyboard:
    """Text entry: the confirmed text lives on recorder.keyboard_text.
    keyboard_text = None means the user cancelled (isConfirmed() -> False)."""

    def __init__(self, default="", heading=""):
        self.default = default
        self.heading = heading

    def doModal(self):
        pass

    def isConfirmed(self):
        return get_recorder().keyboard_text is not None

    def getText(self):
        text = get_recorder().keyboard_text
        return self.default if text is None else text


class Player:
    """Plain subclassable player; base calls record to recorder.player_calls."""

    def __init__(self):
        pass

    def _record(self, method, result, *args):
        rec = get_recorder()
        # Scriptable per recorder: `player_values[method]` overrides the stub
        # default so tests can drive getTime/getTotalTime/etc. (Task 10).
        value = rec.player_values.get(method, result)
        rec.player_calls.append({"method": method, "args": args, "result": value})
        return value

    def isPlayingVideo(self):
        return self._record("isPlayingVideo", False)

    def getPlayingFile(self):
        return self._record("getPlayingFile", "")

    def getTime(self):
        return self._record("getTime", 0.0)

    def getTotalTime(self):
        return self._record("getTotalTime", 0.0)

    def seekTime(self, time):
        return self._record("seekTime", True, time)

    def play(self, item=None, listitem=None, windowed=False):
        return self._record("play", None, item, listitem, windowed)


class Monitor:
    """Plain subclassable monitor; abort is driven through `abort_event`."""

    def __init__(self):
        self.abort_event = threading.Event()

    def abortRequested(self):
        return self.abort_event.is_set()

    def waitForAbort(self, timeout):
        # Sleeps up to `timeout` (interruptible) and returns the abort state.
        return self.abort_event.wait(timeout)


class VideoStreamDetail:
    def __init__(self, width=None, height=None, aspect=None, duration=None, codec=None):
        self.width = width
        self.height = height
        self.aspect = aspect
        self.duration = duration
        self.codec = codec


class AudioStreamDetail:
    def __init__(self, codec=None, channels=None, language=None):
        self.codec = codec
        self.channels = channels
        self.language = language


class SubtitleStreamDetail:
    def __init__(self, language=None):
        self.language = language


class Actor:
    def __init__(self, name="", role="", order=-1, thumbnail=""):
        self.name = name
        self.role = role
        self.order = order
        self.thumbnail = thumbnail
