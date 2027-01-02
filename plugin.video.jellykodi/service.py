#!/usr/bin/env python3
"""Start jellykodi-rs and own a single xbmc.Player for JF12 progress writeback."""

from __future__ import annotations

import base64
import json
import os
import signal
import socket
import subprocess
import sys
import threading
import time
from urllib.parse import quote

import xbmc
import xbmcaddon
import xbmcgui

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import addon_config

ADDON = xbmcaddon.Addon()
# Match the daemon's completion threshold in src/state.rs and src/sync/schema.rs.
COMPLETED_THRESHOLD = 0.90
xbmc.log("[jellykodi] service module loaded", xbmc.LOGINFO)


def profile() -> str:
    return addon_config.profile_dir(ADDON)


def sock_path() -> str:
    return addon_config.sock_path(ADDON)


def config_path() -> str:
    return addon_config.config_path(ADDON)


def binary_path() -> str:
    return addon_config.binary_path(ADDON)


def daemon_log_path() -> str:
    return addon_config.daemon_log_path(ADDON)


def ensure_config() -> str | None:
    path = config_path()
    try:
        if addon_config.ensure_config_file(path, ADDON):
            return path
    except addon_config.ConfigError as exc:
        xbmc.log(
            f"[jellykodi] existing config.json is invalid; leaving it unchanged: {exc}",
            xbmc.LOGERROR,
        )
        return path
    return None


def daemon_status() -> dict | None:
    """Query STATUS from jellykodi-rs on the Unix socket (newline-delimited, capped)."""
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(1.0)
            s.connect(sock_path())
            s.sendall(b"STATUS\n")
            buf = bytearray()
            while not buf.endswith(b"\n") and len(buf) < 65536:
                chunk = s.recv(4096)
                if not chunk:
                    break
                buf += chunk
        if not buf:
            return None
        payload = json.loads(bytes(buf).decode("utf-8").strip())
        return payload if isinstance(payload, dict) else None
    except (OSError, ValueError, json.JSONDecodeError):
        return None


def register_kodi_pid() -> bool:
    """Tell the daemon the current Kodi process PID so needs_restart clears only on Kodi restart."""
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(1.0)
            s.connect(sock_path())
            s.sendall(f"HELLO {os.getpid()}\n".encode("utf-8"))
            s.recv(4096)
        return True
    except OSError:
        return False


def daemon_healthy() -> bool:
    """True if an existing daemon answers STATUS on the Unix socket."""
    st = daemon_status()
    return bool(st) and "online" in st


def _refresh_visible_container() -> bool:
    """Refresh the visible container only when media or the home screen is shown."""
    try:
        if xbmc.getCondVisibility("Window.IsMedia") or xbmc.getCondVisibility(
            "Window.IsVisible(home)"
        ):
            xbmc.executebuiltin("Container.Refresh")
            return True
    except Exception as exc:
        xbmc.log(f"[jellykodi] container refresh failed: {exc}", xbmc.LOGWARNING)
    return False


def _notify_kodi_library_updated(full_sync: bool, items: int, needs_restart: bool) -> None:
    """Tell Kodi the video DB changed (matches official Jellyfin for Kodi addon mode)."""
    try:
        if needs_restart:
            xbmc.log("[jellykodi] library swapped via rename; restart required", xbmc.LOGINFO)
            xbmcgui.Dialog().notification(
                "JellyKodi",
                "Library synced — restart Kodi to load",
                xbmcgui.NOTIFICATION_INFO,
                5000,
                False,
            )
            return
        xbmc.executebuiltin("UpdateLibrary(video)")
        _refresh_visible_container()
        if full_sync:
            msg = f"Library synced ({items:,} items)" if items > 0 else "Library sync complete"
            xbmc.log(f"[jellykodi] {msg}; triggered UpdateLibrary(video)", xbmc.LOGINFO)
            xbmcgui.Dialog().notification(
                "JellyKodi", msg, xbmcgui.NOTIFICATION_INFO, 4000, False
            )
        else:
            xbmc.log("[jellykodi] delta sync applied; triggered UpdateLibrary(video)", xbmc.LOGINFO)
    except Exception as exc:
        xbmc.log(f"[jellykodi] library refresh notify failed: {exc}", xbmc.LOGWARNING)


def _handle_library_upgrade_notice(notice: dict, needs_restart: bool) -> None:
    """Show a single Kodi notification for a completed or failed library format upgrade."""
    try:
        kind = notice.get("kind")
        if kind == "succeeded":
            version = int(notice.get("version") or 0)
            items = int(notice.get("items") or 0)
            if needs_restart:
                msg = f"Library updated (format v{version}) \u2014 restart Kodi to load"
                xbmc.log(f"[jellykodi] {msg}", xbmc.LOGINFO)
                xbmcgui.Dialog().notification(
                    "JellyKodi", msg, xbmcgui.NOTIFICATION_INFO, 5000, False
                )
                return
            xbmc.executebuiltin("UpdateLibrary(video)")
            _refresh_visible_container()
            msg = f"Library updated (format v{version}, {items:,} items)"
            xbmc.log(f"[jellykodi] {msg}; triggered UpdateLibrary(video)", xbmc.LOGINFO)
            xbmcgui.Dialog().notification(
                "JellyKodi", msg, xbmcgui.NOTIFICATION_INFO, 5000, False
            )
        elif kind == "failed":
            attempts = int(notice.get("attempts") or 0)
            reason = str(notice.get("reason") or "")
            xbmc.log(
                f"[jellykodi] library format upgrade failed after {attempts} tries: {reason}",
                xbmc.LOGWARNING,
            )
            msg = f"Library update failed after {attempts} tries; keeping current library"
            xbmcgui.Dialog().notification(
                "JellyKodi", msg, xbmcgui.NOTIFICATION_WARNING, 5000, False
            )
    except Exception as exc:
        xbmc.log(f"[jellykodi] library upgrade notify failed: {exc}", xbmc.LOGWARNING)


def library_upgrade_seen_path() -> str:
    return os.path.join(profile(), "library_upgrade_seen.json")


def _daemon_instance_id(st: dict) -> str | None:
    """Return a per-run daemon identifier so PID reuse across reboots resets upgrade state."""
    instance_id = st.get("instance_id")
    if isinstance(instance_id, str) and instance_id:
        return instance_id
    pid = st.get("pid")
    if pid is not None and not isinstance(pid, bool):
        return str(pid)
    return None


def _load_library_upgrade_seen() -> tuple[str | None, int]:
    """Load the last displayed (daemon_id, library_upgrade_gen) pair from profile state."""
    try:
        with open(library_upgrade_seen_path(), "r", encoding="utf-8") as fh:
            data = json.load(fh)
        if isinstance(data, dict):
            daemon_id = data.get("daemon_id")
            if daemon_id is None:
                pid = data.get("pid")
                if isinstance(pid, int) and not isinstance(pid, bool):
                    daemon_id = str(pid)
            gen = int(data.get("gen") or 0)
            if isinstance(daemon_id, str) and daemon_id and gen >= 0:
                return daemon_id, gen
    except (OSError, ValueError, TypeError):
        pass
    return None, 0


def _save_library_upgrade_seen(daemon_id: str | None, gen: int) -> None:
    """Persist the last displayed (daemon_id, library_upgrade_gen) pair atomically."""
    if not daemon_id:
        return
    try:
        path = library_upgrade_seen_path()
        os.makedirs(os.path.dirname(path), exist_ok=True)
        tmp = f"{path}.tmp"
        with open(tmp, "w", encoding="utf-8") as fh:
            json.dump({"daemon_id": daemon_id, "gen": int(gen)}, fh)
        os.replace(tmp, path)
    except Exception as exc:
        xbmc.log(f"[jellykodi] failed to persist library upgrade seen state: {exc}", xbmc.LOGWARNING)


def _process_status_notifications(st: dict, state: dict, persist_upgrade_seen=None) -> None:
    """Process library sync and format-upgrade notifications from a STATUS payload."""
    cur_daemon_id = _daemon_instance_id(st)
    if cur_daemon_id is not None and cur_daemon_id != state.get("seen_daemon_id"):
        state["seen_daemon_id"] = cur_daemon_id
        state["seen_library_upgrade_gen"] = 0

    cur_gen = int(st.get("library_gen") or 0)
    cur_full = st.get("last_full_sync")
    cur_restart = bool(st.get("needs_restart"))
    cur_upgrade_gen = int(st.get("library_upgrade_gen") or 0)
    upgrade_notice = st.get("library_upgrade_notice")

    unseen_failed_upgrade = (
        cur_upgrade_gen > state.get("seen_library_upgrade_gen", 0)
        and isinstance(upgrade_notice, dict)
        and upgrade_notice.get("kind") == "failed"
    )
    if cur_upgrade_gen > state.get("seen_library_upgrade_gen", 0) and isinstance(
        upgrade_notice, dict
    ):
        state["seen_library_upgrade_gen"] = cur_upgrade_gen
        if persist_upgrade_seen is not None:
            persist_upgrade_seen(state.get("seen_daemon_id"), cur_upgrade_gen)
        _handle_library_upgrade_notice(upgrade_notice, cur_restart)
        if upgrade_notice.get("kind") == "succeeded":
            state["seen_library_gen"] = cur_gen
            state["seen_full_sync"] = cur_full
            state["seen_needs_restart"] = cur_restart
            return

    if state.get("seen_library_gen") is None:
        state["seen_library_gen"] = cur_gen
        state["seen_full_sync"] = cur_full
        state["seen_needs_restart"] = (
            False
            if (st.get("library_upgrade_pending") or unseen_failed_upgrade)
            else cur_restart
        )
    else:
        cur_upgrade_pending = bool(st.get("library_upgrade_pending"))
        cur_syncing = bool(st.get("syncing"))
        if cur_upgrade_pending and (cur_syncing or cur_restart):
            # Defer generic library/restart notifications while the pending
            # upgrade is actively syncing or requires a restart, without
            # consuming baselines.
            return
        restart_flipped = (
            cur_restart
            and not state.get("seen_needs_restart", False)
            and not cur_syncing
            and not cur_upgrade_pending
        )
        gen_changed = cur_gen != state["seen_library_gen"]
        full_changed = (
            bool(cur_full and cur_full != state.get("seen_full_sync"))
            and not cur_upgrade_pending
        )
        if restart_flipped or gen_changed or full_changed:
            is_full = full_changed or restart_flipped
            state["seen_library_gen"] = cur_gen
            if not cur_upgrade_pending:
                state["seen_full_sync"] = cur_full
                state["seen_needs_restart"] = cur_restart
            _notify_kodi_library_updated(
                full_sync=is_full,
                items=int(st.get("library_items") or 0),
                needs_restart=cur_restart,
            )
        elif not cur_restart:
            state["seen_needs_restart"] = False


def daemon_pid_path() -> str:
    return os.path.join(profile(), "jellykodi.pid")


def _cmdline_is_daemon(raw: bytes, bin_path: str) -> bool:
    cmdline = raw.decode("utf-8", errors="ignore")
    parts = [part for part in cmdline.split("\x00") if part]
    if not parts or bin_path not in cmdline:
        return False
    if len(parts) >= 2 and parts[1] == "setup":
        return False
    return True


def _pid_matches_binary(pid: int, bin_path: str) -> bool:
    try:
        with open(f"/proc/{pid}/cmdline", "rb") as fh:
            raw = fh.read()
        return _cmdline_is_daemon(raw, bin_path)
    except OSError:
        return False


def _write_pid_file(pid: int) -> None:
    path = daemon_pid_path()
    try:
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8") as fh:
            fh.write(f"{pid}\n")
    except OSError as exc:
        xbmc.log(f"[jellykodi] write pid file failed: {exc}", xbmc.LOGWARNING)


def _remove_pid_file() -> None:
    try:
        os.remove(daemon_pid_path())
    except OSError:
        pass


def _daemon_process_pids(bin_path: str) -> list[int]:
    """Running daemon PIDs matching this addon's binary path (excluding ourselves)."""
    try:
        out = subprocess.check_output(["pgrep", "-f", bin_path], text=True, timeout=5)
    except (subprocess.CalledProcessError, FileNotFoundError, subprocess.TimeoutExpired):
        return []
    pids = []
    for pid_s in out.split():
        try:
            pid = int(pid_s.strip())
        except ValueError:
            continue
        if pid != os.getpid() and _pid_matches_binary(pid, bin_path):
            pids.append(pid)
    return pids


def _stop_daemon_by_pid_or_pgrep(bin_path: str) -> None:
    """Terminate daemon identified by jellykodi.pid (verified via /proc/pid/cmdline),
    falling back to pgrep -f (timeout=5) only if no valid PID file exists."""
    pid_file = daemon_pid_path()
    if os.path.isfile(pid_file):
        try:
            with open(pid_file, encoding="utf-8") as fh:
                pid = int(fh.read().strip())
            if pid != os.getpid() and _pid_matches_binary(pid, bin_path):
                os.kill(pid, signal.SIGTERM)
                xbmc.log(f"[jellykodi] stopped daemon pid={pid} via pidfile", xbmc.LOGINFO)
                _remove_pid_file()
                return
        except (OSError, ValueError, ProcessLookupError, PermissionError):
            pass
    for pid in _daemon_process_pids(bin_path):
        try:
            os.kill(pid, signal.SIGTERM)
            xbmc.log(f"[jellykodi] stopped stale daemon pid={pid}", xbmc.LOGINFO)
        except (ProcessLookupError, PermissionError):
            pass
    _remove_pid_file()


def stop_stale_daemon() -> None:
    """Kill leftover jellykodi-rs only if it is unhealthy (never interrupt a live sync)."""
    if daemon_healthy():
        xbmc.log("[jellykodi] existing daemon healthy — not restarting", xbmc.LOGINFO)
        return
    _stop_daemon_by_pid_or_pgrep(binary_path())
    time.sleep(0.5)
    sock = sock_path()
    if os.path.exists(sock):
        try:
            os.remove(sock)
        except OSError:
            pass


def _setting_on(name: str) -> bool:
    return ADDON.getSetting(name) == "true"


def _sticky_play_url(
    item_id: str, name: str, tier, hdr: str, account_key: str = ""
) -> str:
    return (
        "plugin://plugin.video.jellykodi/?mode=play"
        f"&id={quote(item_id, safe='')}"
        "&resume=false&auto_version=true"
        f"&prefer_name={quote(str(name or ''), safe='')}"
        f"&prefer_tier={quote(str(tier or ''), safe='')}"
        f"&prefer_hdr={quote(str(hdr or ''), safe='')}"
        f"&account_key={quote(str(account_key or ''), safe='')}"
    )


def _play_next(
    item_id: str,
    series_id: str,
    name: str = "",
    tier: str = "",
    hdr: str = "",
    account_key: str = "",
) -> None:
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(8.0)
            s.connect(sock_path())
            command = f"NEXT {item_id} {series_id} {account_key}".strip()
            s.sendall((command + "\n").encode("utf-8"))
            raw = s.recv(4096)
        payload = json.loads(raw.decode("utf-8").strip() or "{}")
        nxt = payload.get("id")
        if nxt:
            xbmc.executebuiltin(
                f"PlayMedia({_sticky_play_url(nxt, name, tier, hdr, account_key)})"
            )
    except Exception as exc:
        xbmc.log(f"[jellykodi] play next skipped: {exc}", xbmc.LOGINFO)


def _decode_upnext_payload(encoded: str) -> dict:
    try:
        raw = bytes.fromhex(encoded)
    except ValueError:
        raw = base64.b64decode(encoded, validate=True)
    decoded = json.loads(raw.decode("utf-8"))
    return decoded if isinstance(decoded, dict) else {}


def _send_upnext_notification(blob: str) -> None:
    if not blob:
        return
    try:
        rpc = {
            "jsonrpc": "2.0",
            "method": "JSONRPC.NotifyAll",
            "params": {
                "sender": "plugin.video.jellykodi.SIGNAL",
                "message": "upnext_data",
                "data": [blob],
            },
            "id": 1,
        }
        resp = xbmc.executeJSONRPC(json.dumps(rpc))
        level = xbmc.LOGWARNING if isinstance(resp, str) and '"error"' in resp else xbmc.LOGINFO
        xbmc.log(f"[jellykodi] up next notify sent resp={resp}", level)
    except Exception as exc:
        xbmc.log(f"[jellykodi] up next notify failed: {exc}", xbmc.LOGWARNING)


class UpNextMonitor(xbmc.Monitor):
    def onNotification(self, sender, method, data):
        try:
            if (sender or "").lower() != "upnextprovider.signal":
                return
            signal = (method or "").split(".", 1)[-1]
            if signal != "plugin.video.jellykodi_play_action":
                return
            data_json = json.loads(data) if data else []
            play_info = {}
            if isinstance(data_json, list) and data_json and isinstance(data_json[0], str):
                play_info = _decode_upnext_payload(data_json[0])
            item_id = play_info.get("item_id") or ""
            if not item_id:
                return
            url = _sticky_play_url(
                item_id,
                play_info.get("prefer_name") or "",
                play_info.get("prefer_tier") or "",
                play_info.get("prefer_hdr") or "",
                play_info.get("account_key") or "",
            )
            xbmc.log(f"[jellykodi] up next play_action item_id={item_id}", xbmc.LOGINFO)
            xbmc.executebuiltin(f"PlayMedia({url})")
        except Exception as exc:
            xbmc.log(f"[jellykodi] up next play skipped: {exc}", xbmc.LOGINFO)


def notify_daemon(payload: dict) -> dict | None:
    try:
        xbmc.log(
            f"[jellykodi] notify_daemon event={payload.get('event')} item={payload.get('item_id')} pos={payload.get('pos')}",
            xbmc.LOGINFO,
        )
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(2.0)
            s.connect(sock_path())
            s.sendall(b"EVENT " + json.dumps(payload).encode("utf-8") + b"\n")
            raw = s.recv(4096)
        if not raw:
            return None
        reply = json.loads(raw.decode("utf-8").strip())
        return reply if isinstance(reply, dict) else None
    except Exception as exc:
        xbmc.log(f"[jellykodi] notify_daemon error: {exc}", xbmc.LOGWARNING)
        return None


class UnifiedJellyPlayer(xbmc.Player):
    def __init__(self) -> None:
        super().__init__()
        self.current_pos = 0.0
        self.duration = 0.0
        self.item_id = ""
        self.media_source_id = ""
        self.play_session_id = ""
        self.play_method = "DirectPlay"
        self.series_id = ""
        self.account_key = ""
        self.next_media_type = ""
        self.intro_skipped = False

    def _notify(self, payload: dict) -> dict | None:
        if self.account_key:
            payload["account_key"] = self.account_key
        return notify_daemon(payload)

    def _capture_ids(self) -> None:
        try:
            win = xbmcgui.Window(10000)
            self.account_key = win.getProperty("jellykodi.account_key")
            self.item_id = win.getProperty("jellykodi.item_id")
            self.media_source_id = win.getProperty("jellykodi.media_source_id")
            self.play_session_id = win.getProperty("jellykodi.play_session_id")
            self.play_method = win.getProperty("jellykodi.play_method") or "DirectPlay"
            self.duration = float(win.getProperty("jellykodi.duration") or 0.0)
            self.series_id = win.getProperty("jellykodi.series_id")
            self.next_media_type = win.getProperty("jellykodi.next_media_type")
        except Exception:
            pass
        if not self.item_id:
            try:
                f = self.getPlayingFile()
                if "id=" in f:
                    self.item_id = f.split("id=")[1].split("&")[0]
                elif "/Videos/" in f:
                    parts = f.split("/Videos/")[1].split("/")
                    if parts:
                        self.item_id = parts[0]
            except Exception:
                pass
        xbmc.log(
            f"[jellykodi] captured ids: item_id={self.item_id} session={self.play_session_id} method={self.play_method} dur={self.duration}",
            xbmc.LOGINFO,
        )

    def _cache_played_duration(self) -> None:
        """Cache the played source's positive duration, overriding metadata."""
        try:
            played_duration = self.getTotalTime()
        except Exception:
            return
        if played_duration > 0.0:
            self.duration = played_duration

    def onAVStarted(self) -> None:
        xbmc.log("[jellykodi] onAVStarted", xbmc.LOGINFO)
        if self.isPlayingVideo():
            self._capture_ids()
            if self.item_id:
                try:
                    self.current_pos = self.getTime()
                except RuntimeError:
                    self.current_pos = 0.0
                try:
                    win = xbmcgui.Window(10000)
                    req_offset = float(win.getProperty("jellykodi.start_offset") or 0.0)
                    if req_offset > 5.0 and self.current_pos < 3.0:
                        xbmc.log(f"[jellykodi] onAVStarted seeking to start_offset={req_offset}", xbmc.LOGINFO)
                        self.seekTime(req_offset)
                        self.current_pos = req_offset
                except Exception as exc:
                    xbmc.log(f"[jellykodi] seekTime error: {exc}", xbmc.LOGWARNING)
                reply = self._notify(
                    {
                        "event": "started",
                        "file": self.getPlayingFile(),
                        "item_id": self.item_id,
                        "media_source_id": self.media_source_id,
                        "play_session_id": self.play_session_id,
                        "play_method": self.play_method,
                        "pos": self.current_pos,
                        "duration": self.duration,
                    }
                )
                if not (isinstance(reply, dict) and reply.get("ignored")):
                    self._notify_upnext()

    def _notify_upnext(self) -> None:
        # Skip the whole round trip (send AND payload consumption) when Up Next
        # is absent — same cond/polarity as the onPlayBackEnded _play_next gate.
        upnext_installed = False
        try:
            upnext_installed = xbmc.getCondVisibility("System.HasAddon(service.upnext)")
        except Exception:
            pass
        if not upnext_installed:
            xbmc.log(
                f"[jellykodi] up next notify skipped: service.upnext not installed item={self.item_id}",
                xbmc.LOGINFO,
            )
            return
        try:
            win = xbmcgui.Window(10000)
            if (
                win.getProperty("jellykodi.item_id") != self.item_id
                or win.getProperty("jellykodi.play_session_id") != self.play_session_id
            ):
                xbmc.log(
                    f"[jellykodi] up next notify skipped: session mismatch item={self.item_id}",
                    xbmc.LOGINFO,
                )
                return
            blob = win.getProperty("jellykodi.upnext_payload")
            if not blob:
                xbmc.log(
                    f"[jellykodi] up next notify skipped: no next episode payload for item={self.item_id}",
                    xbmc.LOGINFO,
                )
                return
            win.clearProperty("jellykodi.upnext_payload")
        except Exception as exc:
            xbmc.log(f"[jellykodi] up next property read failed: {exc}", xbmc.LOGWARNING)
            return
        _send_upnext_notification(blob)

    def onPlayBackSeek(self, time: int, seek_offset: int) -> None:
        xbmc.log(f"[jellykodi] onPlayBackSeek time={time} seek_offset={seek_offset}", xbmc.LOGINFO)
        if not self.item_id:
            self._capture_ids()
        if time:
            self.current_pos = float(time) / 1000.0
        else:
            try:
                self.current_pos = self.getTime()
            except RuntimeError:
                pass
        self._cache_played_duration()
        xbmc.log(
            f"[jellykodi] onPlayBackSeek resolved pos={self.current_pos:.1f}s dur={self.duration:.1f}s",
            xbmc.LOGINFO,
        )
        if self.item_id:
            self._notify(
                {
                    "event": "progress",
                    "item_id": self.item_id,
                    "media_source_id": self.media_source_id,
                    "play_session_id": self.play_session_id,
                    "play_method": self.play_method,
                    "pos": self.current_pos,
                    "duration": self.duration,
                }
            )

    def onPlayBackResumed(self) -> None:
        xbmc.log("[jellykodi] onPlayBackResumed", xbmc.LOGINFO)
        if not self.item_id:
            self._capture_ids()
        try:
            self.current_pos = self.getTime()
        except RuntimeError:
            pass
        if self.item_id:
            self._notify(
                {
                    "event": "progress",
                    "item_id": self.item_id,
                    "media_source_id": self.media_source_id,
                    "play_session_id": self.play_session_id,
                    "play_method": self.play_method,
                    "pos": self.current_pos,
                    "duration": self.duration,
                }
            )

    def onPlayBackPaused(self) -> None:
        xbmc.log("[jellykodi] onPlayBackPaused", xbmc.LOGINFO)
        if not self.item_id:
            self._capture_ids()
        try:
            self.current_pos = self.getTime()
        except RuntimeError:
            pass
        if self.item_id:
            self._notify(
                {
                    "event": "paused",
                    "item_id": self.item_id,
                    "media_source_id": self.media_source_id,
                    "play_session_id": self.play_session_id,
                    "play_method": self.play_method,
                    "pos": self.current_pos,
                    "duration": self.duration,
                }
            )

    def onPlayBackStopped(self) -> None:
        xbmc.log(f"[jellykodi] onPlayBackStopped item_id={self.item_id} pos={self.current_pos}", xbmc.LOGINFO)
        if not self.item_id:
            self._capture_ids()
        if self.item_id:
            try:
                self.current_pos = self.getTime()
            except RuntimeError:
                pass
            self._notify(
                {
                    "event": "stopped",
                    "item_id": self.item_id,
                    "media_source_id": self.media_source_id,
                    "play_session_id": self.play_session_id,
                    "play_method": self.play_method,
                    "pos": self.current_pos,
                    "duration": self.duration,
                }
            )
            # Plezy/Findroid architecture: trigger immediate container refresh
            _refresh_visible_container()
            self._clear_session()

    def onPlayBackEnded(self) -> None:
        xbmc.log(f"[jellykodi] onPlayBackEnded item_id={self.item_id}", xbmc.LOGINFO)
        if not self.item_id:
            self._capture_ids()
        if self.item_id:
            # Kodi also fires onPlayBackEnded() when a truncated HTTP read hits
            # EOF mid-stream; avoid marking unwatched media completed or skipping
            # ahead to the next episode. Re-read the live position/length first:
            # the service loop samples every 2s, so a natural end (especially of
            # a short item) can otherwise look premature, and a multi-version
            # item's stored length can differ from the source that played.
            try:
                self.current_pos = self.getTime()
            except RuntimeError:
                pass
            self._cache_played_duration()
            # If getTime() is gone (playback already stopped) the cached sample
            # is all we have. A natural end and a truncated read are then
            # indistinguishable, and wall time is not playback time (a stalled
            # stream can sit on an old position for a long while), so fall back
            # to the plain threshold instead of guessing that a low position
            # reached the end. That keeps the original truncated-stream fix.
            premature = (
                self.duration > 0.0
                and (self.current_pos / self.duration) < COMPLETED_THRESHOLD
            )
            if premature:
                xbmc.log(
                    f"[jellykodi] onPlayBackEnded premature EOF item_id={self.item_id} "
                    f"pos={self.current_pos:.1f}s dur={self.duration:.1f}s; reporting stopped",
                    xbmc.LOGWARNING,
                )
                event = "stopped"
                report_pos = self.current_pos
            else:
                event = "ended"
                report_pos = self.duration if self.duration > 0.0 else self.current_pos
            item_id = self.item_id
            series_id = self.series_id
            account_key = self.account_key
            version_name = ""
            version_tier = ""
            version_hdr = ""
            try:
                win = xbmcgui.Window(10000)
                version_name = win.getProperty("jellykodi.version_name")
                version_tier = win.getProperty("jellykodi.version_tier")
                version_hdr = win.getProperty("jellykodi.version_hdr")
            except Exception:
                pass
            upnext_installed = False
            try:
                upnext_installed = xbmc.getCondVisibility("System.HasAddon(service.upnext)")
            except Exception:
                pass
            play_next_enabled = _setting_on("play_next")
            next_playback = upnext_installed or play_next_enabled
            payload = {
                "event": event,
                "item_id": self.item_id,
                "media_source_id": self.media_source_id,
                "play_session_id": self.play_session_id,
                "play_method": self.play_method,
                "pos": report_pos,
                "duration": self.duration,
            }
            if (
                event == "ended"
                and self.next_media_type
                and not premature
                and series_id
                and next_playback
            ):
                payload["next_media_type"] = self.next_media_type
            reply = self._notify(payload)
            accepted = not (isinstance(reply, dict) and reply.get("ignored"))
            _refresh_visible_container()
            self._clear_session()
            if (
                accepted
                and not premature
                and item_id
                and series_id
                and play_next_enabled
                and not upnext_installed
            ):
                _play_next(
                    item_id,
                    series_id,
                    version_name,
                    version_tier,
                    version_hdr,
                    account_key,
                )

    def onPlayBackError(self) -> None:
        xbmc.log(f"[jellykodi] onPlayBackError item_id={self.item_id}", xbmc.LOGINFO)
        if not self.item_id:
            self._capture_ids()
        if self.item_id:
            try:
                self.current_pos = self.getTime()
            except RuntimeError:
                pass
            self._notify(
                {
                    "event": "stopped",
                    "item_id": self.item_id,
                    "media_source_id": self.media_source_id,
                    "play_session_id": self.play_session_id,
                    "play_method": self.play_method,
                    "pos": self.current_pos,
                    "duration": self.duration,
                    "failed": True,
                }
            )
            _refresh_visible_container()
            self._clear_session()

    def _clear_session(self) -> None:
        self.intro_skipped = False
        old_item_id = self.item_id
        old_play_session_id = self.play_session_id
        self.item_id = ""
        self.media_source_id = ""
        self.play_session_id = ""
        self.play_method = "DirectPlay"
        self.series_id = ""
        self.account_key = ""
        self.duration = 0.0
        self.next_media_type = ""
        try:
            win = xbmcgui.Window(10000)
            if (
                win.getProperty("jellykodi.item_id") != old_item_id
                or win.getProperty("jellykodi.play_session_id") != old_play_session_id
            ):
                return
            win.clearProperty("jellykodi.item_id")
            win.clearProperty("jellykodi.media_source_id")
            win.clearProperty("jellykodi.play_session_id")
            win.clearProperty("jellykodi.play_method")
            win.clearProperty("jellykodi.duration")
            win.clearProperty("jellykodi.start_offset")
            win.clearProperty("jellykodi.intro_start")
            win.clearProperty("jellykodi.intro_end")
            win.clearProperty("jellykodi.series_id")
            win.clearProperty("jellykodi.account_key")
            win.clearProperty("jellykodi.next_media_type")
            win.clearProperty("jellykodi.version_name")
            win.clearProperty("jellykodi.version_tier")
            win.clearProperty("jellykodi.version_hdr")
            win.clearProperty("jellykodi.upnext_payload")
        except Exception:
            pass


def _open_daemon_log(path: str, max_bytes: int = 2 * 1024 * 1024):
    """Open daemon.log in append mode, rotating to .1 when size >= max_bytes."""
    try:
        if os.path.isfile(path) and os.path.getsize(path) >= max_bytes:
            os.replace(path, f"{path}.1")
    except OSError as exc:
        xbmc.log(f"[jellykodi] daemon.log rotate failed: {exc}", xbmc.LOGWARNING)
    return open(path, "ab", buffering=0)


class _RotatingDaemonLog:
    """Service-owned daemon.log writer; rotation is serialized with writes."""

    def __init__(self, path: str, max_bytes: int = 2 * 1024 * 1024):
        self.path = path
        self.max_bytes = max_bytes
        self._lock = threading.Lock()
        self._fh = None
        self._size = 0
        self._closed = False

    def _open_locked(self) -> None:
        self._fh = _open_daemon_log(self.path, self.max_bytes)
        try:
            self._size = os.path.getsize(self.path)
        except OSError:
            self._size = 0

    def _rotate_locked(self) -> None:
        _close_daemon_log(self._fh)
        self._fh = None
        try:
            os.replace(self.path, f"{self.path}.1")
        except OSError as exc:
            xbmc.log(f"[jellykodi] daemon.log rotate failed: {exc}", xbmc.LOGWARNING)
        self._open_locked()

    def write(self, data: bytes) -> None:
        if not data:
            return
        with self._lock:
            if self._closed:
                return
            try:
                if self._fh is None:
                    self._open_locked()
                if self._size + len(data) >= self.max_bytes:
                    self._rotate_locked()
                self._fh.write(data)
                self._size += len(data)
            except OSError as exc:
                xbmc.log(f"[jellykodi] daemon.log write failed: {exc}", xbmc.LOGWARNING)

    def close(self) -> None:
        with self._lock:
            self._closed = True
            _close_daemon_log(self._fh)
            self._fh = None


def _pump_daemon_output(stream, writer: _RotatingDaemonLog) -> None:
    try:
        while True:
            chunk = stream.read(4096)
            if not chunk:
                break
            writer.write(chunk)
    except (OSError, ValueError):
        pass
    finally:
        try:
            stream.close()
        except OSError:
            pass


def _spawn_daemon(bin_path: str, cfg: str, log_writer: _RotatingDaemonLog):
    proc = subprocess.Popen(
        [bin_path, "--config", cfg],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        bufsize=0,
        start_new_session=True,
    )
    if proc.stdout is not None:
        pump = threading.Thread(
            target=_pump_daemon_output,
            args=(proc.stdout, log_writer),
            daemon=True,
        )
        pump.start()
        proc._log_pump = pump
    return proc


def _cleanup_stale_skin_flags() -> None:
    """Remove /tmp/jellykodi-skin-<pid> flags belonging to dead processes."""
    prefix = "jellykodi-skin-"
    try:
        entries = os.listdir("/tmp")
    except OSError:
        return
    for name in entries:
        if not name.startswith(prefix):
            continue
        pid_s = name[len(prefix) :]
        try:
            pid = int(pid_s)
            if pid <= 0:
                continue
            os.kill(pid, 0)
        except ProcessLookupError:
            try:
                os.remove(os.path.join("/tmp", name))
            except OSError:
                pass
        except (ValueError, OverflowError, PermissionError, OSError):
            pass


def _close_daemon_log(log_fh) -> None:
    """Close the daemon.log handle quietly. Exactly one handle is live per
    daemon spawn: closed before a respawn reassigns it, and at service exit."""
    if log_fh is not None:
        try:
            log_fh.close()
        except Exception:
            pass


def run_service() -> None:
    xbmc.log("[jellykodi] run_service enter", xbmc.LOGINFO)
    _cleanup_stale_skin_flags()
    cfg = ensure_config()
    bin_path = binary_path()
    setup_notified = False
    if cfg is not None:
        stop_stale_daemon()
    proc = None
    log_writer = _RotatingDaemonLog(daemon_log_path())
    last_spawn_at = 0.0
    restart_backoff = 2.0
    next_spawn_at = 0.0
    restart_requested = False
    adopted = daemon_healthy() if cfg is not None else False
    if adopted:
        xbmc.log("[jellykodi] adopting already-running daemon", xbmc.LOGINFO)
    elif cfg is not None and os.path.isfile(bin_path) and os.access(bin_path, os.X_OK):
        proc = _spawn_daemon(bin_path, cfg, log_writer)
        _write_pid_file(proc.pid)
        last_spawn_at = time.monotonic()
        xbmc.log(f"[jellykodi] started daemon pid={proc.pid} bin={bin_path}", xbmc.LOGINFO)
    elif cfg is not None:
        xbmc.log(f"[jellykodi] missing binary at {bin_path}", xbmc.LOGERROR)

    player = UnifiedJellyPlayer()
    monitor = UpNextMonitor()
    widgets_primed = False
    pid_registered = False
    saved_upgrade_pid, saved_upgrade_gen = _load_library_upgrade_seen()
    notif_state = {
        "seen_library_gen": None,
        "seen_full_sync": None,
        "seen_needs_restart": False,
        "seen_daemon_id": saved_upgrade_pid,
        "seen_library_upgrade_gen": saved_upgrade_gen,
    }
    seen_widget_gen = None
    force_widget_refresh = True
    next_prime_attempt = 0.0
    _tick = 0
    try:
        while not monitor.abortRequested():
            _tick += 1
            if cfg is None:
                cfg = ensure_config()
                if cfg is None:
                    if not setup_notified:
                        setup_notified = True
                        xbmc.log(
                            "[jellykodi] setup required; waiting for a complete config",
                            xbmc.LOGWARNING,
                        )
                        try:
                            xbmcgui.Dialog().notification(
                                "JellyKodi",
                                "Setup required in Settings -> Jellyfin -> Setup wizard",
                                xbmcgui.NOTIFICATION_INFO,
                                5000,
                            )
                        except Exception:
                            pass
                    if monitor.waitForAbort(2.0):
                        break
                    continue
                xbmc.log("[jellykodi] setup completed; starting daemon", xbmc.LOGINFO)
                restart_requested = True
                next_spawn_at = 0.0
            if not pid_registered and register_kodi_pid():
                pid_registered = True
            # Capture library baseline before widget prime (which can block up to 90s)
            # so a sync that finishes during startup still triggers refresh + notification.
            if notif_state["seen_library_gen"] is None:
                st0 = daemon_status()
                if st0 is not None:
                    notif_state["seen_library_gen"] = int(st0.get("library_gen") or 0)
                    notif_state["seen_full_sync"] = st0.get("last_full_sync")
                    st0_daemon_id = _daemon_instance_id(st0)
                    st0_seen_gen = notif_state.get("seen_library_upgrade_gen", 0)
                    if st0_daemon_id is not None and st0_daemon_id != notif_state.get(
                        "seen_daemon_id"
                    ):
                        st0_seen_gen = 0
                    st0_notice = st0.get("library_upgrade_notice")
                    st0_upgrade_gen = int(st0.get("library_upgrade_gen") or 0)
                    st0_unseen_failure = (
                        st0_upgrade_gen > st0_seen_gen
                        and isinstance(st0_notice, dict)
                        and st0_notice.get("kind") == "failed"
                    )
                    notif_state["seen_needs_restart"] = (
                        False
                        if (st0.get("library_upgrade_pending") or st0_unseen_failure)
                        else bool(st0.get("needs_restart"))
                    )
                    seen_widget_gen = int(st0.get("widget_gen") or 0)
            # Skin builds home containers before this service starts the daemon.
            # ReloadSkin once per Kodi process after the widget cache is warm.
            # The flag is keyed by the Kodi pid so a skin reload does not loop,
            # and the next boot (new pid) refreshes again.
            if (
                not widgets_primed
                and daemon_healthy()
                and time.monotonic() >= next_prime_attempt
            ):
                try:
                    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
                        s.settimeout(90.0)
                        s.connect(sock_path())
                        s.sendall(b"PRIME_WIDGETS\n")
                        buf = bytearray()
                        while not buf.endswith(b"\n") and len(buf) < 65536:
                            chunk = s.recv(4096)
                            if not chunk:
                                break
                            buf += chunk
                    reply = json.loads(bytes(buf).decode("utf-8").strip()) if buf else {}
                    if not (isinstance(reply, dict) and reply.get("ok")):
                        err = reply.get("error") if isinstance(reply, dict) else reply
                        raise RuntimeError(str(err) if err else "widget prime failed")
                    widgets_primed = True
                    skin_flag = f"/tmp/jellykodi-skin-{os.getpid()}"
                    if not os.path.exists(skin_flag):
                        open(skin_flag, "w").close()
                        xbmc.executebuiltin("ReloadSkin()")
                        xbmc.log("[jellykodi] primed widgets + ReloadSkin", xbmc.LOGINFO)
                except (OSError, ValueError, RuntimeError) as exc:
                    xbmc.log(f"[jellykodi] widget prime defer: {exc}", xbmc.LOGWARNING)
                    # Retry with a delay so a persistently slow server is not
                    # hit again on every loop iteration.
                    next_prime_attempt = time.monotonic() + 30.0
            restart_flag = os.path.join(profile(), ".restart_daemon")
            if os.path.exists(restart_flag):
                try:
                    os.remove(restart_flag)
                except OSError:
                    pass
                restart_requested = True
                next_spawn_at = 0.0
                restart_backoff = 2.0
                if proc is not None and proc.poll() is None:
                    proc.terminate()
                    xbmc.log("[jellykodi] restarting daemon after settings apply", xbmc.LOGINFO)
                else:
                    _stop_daemon_by_pid_or_pgrep(bin_path)
            if proc is not None and proc.poll() is not None:
                now = time.monotonic()
                if not restart_requested and next_spawn_at == 0.0:
                    if last_spawn_at and (now - last_spawn_at) >= 60.0:
                        restart_backoff = 2.0
                    next_spawn_at = now + restart_backoff
                    xbmc.log(
                        f"[jellykodi] daemon exited code={proc.returncode}; "
                        f"restarting in {restart_backoff:.0f}s",
                        xbmc.LOGWARNING,
                    )
                    restart_backoff = min(restart_backoff * 2.0, 60.0)
                if restart_requested or now >= next_spawn_at:
                    if restart_requested:
                        xbmc.log(
                            f"[jellykodi] daemon exited code={proc.returncode}; restarting",
                            xbmc.LOGWARNING,
                        )
                    restart_requested = False
                    next_spawn_at = 0.0
                    proc = _spawn_daemon(bin_path, cfg, log_writer)
                    _write_pid_file(proc.pid)
                    last_spawn_at = time.monotonic()
                    pid_registered = False
                    force_widget_refresh = True
            elif proc is None and cfg is not None and not daemon_healthy():
                # Adopted daemon died, or never started — bring it back with backoff.
                # Wait for the previous process to exit so a replacement never
                # overlaps its staging build or live-DB swap.
                if _daemon_process_pids(bin_path):
                    xbmc.log(
                        "[jellykodi] previous daemon still exiting; deferring replacement",
                        xbmc.LOGDEBUG,
                    )
                elif os.path.isfile(bin_path) and os.access(bin_path, os.X_OK):
                    now = time.monotonic()
                    if not restart_requested and next_spawn_at == 0.0:
                        if last_spawn_at and (now - last_spawn_at) >= 60.0:
                            restart_backoff = 2.0
                        next_spawn_at = now + restart_backoff
                        xbmc.log(
                            f"[jellykodi] missing daemon detected; "
                            f"restarting in {restart_backoff:.0f}s",
                            xbmc.LOGWARNING,
                        )
                        restart_backoff = min(restart_backoff * 2.0, 60.0)
                    if restart_requested or now >= next_spawn_at:
                        restart_requested = False
                        next_spawn_at = 0.0
                        proc = _spawn_daemon(bin_path, cfg, log_writer)
                        _write_pid_file(proc.pid)
                        last_spawn_at = now
                        pid_registered = False
                        force_widget_refresh = True
                        xbmc.log(
                            f"[jellykodi] restarted missing daemon pid={proc.pid}",
                            xbmc.LOGWARNING,
                        )
            if player.isPlayingVideo():
                if not player.item_id:
                    player._capture_ids()
                try:
                    player.current_pos = player.getTime()
                    if _setting_on("intro_skip") and not player.intro_skipped:
                        win = xbmcgui.Window(10000)
                        intro_end = float(win.getProperty("jellykodi.intro_end") or 0)
                        intro_start = float(win.getProperty("jellykodi.intro_start") or 0)
                        if (
                            intro_end > intro_start
                            and intro_start <= player.current_pos < intro_end - 1
                        ):
                            player.seekTime(intro_end)
                            player.intro_skipped = True
                    player._cache_played_duration()
                    if _tick % 5 == 0 and player.item_id:
                        player._notify(
                            {
                                "event": "progress",
                                "item_id": player.item_id,
                                "media_source_id": player.media_source_id,
                                "play_session_id": player.play_session_id,
                                "play_method": player.play_method,
                                "pos": player.current_pos,
                                "duration": player.duration,
                            }
                        )
                except RuntimeError:
                    pass
            if _tick % 3 == 0 and not player.isPlayingVideo():
                st = daemon_status()
                if st is not None:
                    _process_status_notifications(
                        st,
                        notif_state,
                        persist_upgrade_seen=_save_library_upgrade_seen,
                    )
                    # A stop fast path may publish after the first widget read was
                    # served. Refresh once more when its generation advances.
                    cur_widget_gen = int(st.get("widget_gen") or 0)
                    if force_widget_refresh:
                        # A new daemon starts widget_gen at zero, so comparing
                        # counters cannot prove its cache was read. Force one
                        # re-read for the first status from each daemon.
                        if _refresh_visible_container():
                            force_widget_refresh = False
                            seen_widget_gen = cur_widget_gen
                            xbmc.log(
                                "[jellykodi] new daemon; refreshed containers",
                                xbmc.LOGINFO,
                            )
                        else:
                            xbmc.log(
                                "[jellykodi] container refresh deferred: no media/home window",
                                xbmc.LOGDEBUG,
                            )
                    elif seen_widget_gen is None:
                        seen_widget_gen = cur_widget_gen
                    elif cur_widget_gen != seen_widget_gen:
                        if _refresh_visible_container():
                            seen_widget_gen = cur_widget_gen
                            xbmc.log(
                                "[jellykodi] widget generation advanced; refreshed container",
                                xbmc.LOGINFO,
                            )
                        else:
                            xbmc.log(
                                "[jellykodi] widget refresh deferred: no media/home window",
                                xbmc.LOGDEBUG,
                            )
            if monitor.waitForAbort(2.0):
                break
    finally:
        # Only stop a daemon we spawned. Adopted/external daemons keep running
        # across skin reloads so a mid-sync full import is not thrown away.
        if proc and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
        pump = getattr(proc, "_log_pump", None) if proc is not None else None
        if pump is not None:
            pump.join(timeout=1.0)
        log_writer.close()
        xbmc.log("[jellykodi] run_service exit", xbmc.LOGINFO)


if __name__ == "__main__":
    run_service()
