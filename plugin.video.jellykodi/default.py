#!/usr/bin/env python3
"""Thin warm shim: Unix-socket IPC to jellykodi-rs (Jellyfin 12)."""

from __future__ import annotations

import json
import os
import socket
import sys
import time
from urllib.parse import parse_qsl, quote, urlencode

import xbmc
import xbmcaddon
import xbmcgui
import xbmcplugin
import xbmcvfs

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from version_match import match_sticky as _match_sticky
import addon_config

ADDON = xbmcaddon.Addon()
HANDLE = int(sys.argv[1]) if len(sys.argv) > 1 else -1

# Safe VideoInfoTag media types (Python 3.14 / Arctic home widgets).
_SAFE_MEDIA = {
    "movie": "movie",
    "episode": "episode",
    "tvshow": "tvshow",
    "season": "season",
    "musicvideo": "musicvideo",
    "video": "video",
    "set": "movie",
}


def addon_data_path() -> str:
    return addon_config.profile_dir(ADDON)


def sock_path() -> str:
    return addon_config.sock_path(ADDON)


def ipc_call(command: str, timeout: float = 25.0, wait_daemon: float = 45.0):
    """Talk to jellykodi-rs. Wait for the socket on boot — Arctic home widgets
    fire GetDirectory before the service has spawned the daemon; failing fast
    leaves NumItems=0 and the right-side rows stay permanently hidden.
    """
    path = sock_path()
    deadline = time.time() + max(0.0, wait_daemon)
    last_err: Exception | None = None
    while True:
        try:
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
                s.settimeout(timeout)
                s.connect(path)
                s.sendall(command.encode("utf-8") + b"\n")
                chunks = []
                while True:
                    chunk = s.recv(65536)
                    if not chunk:
                        break
                    chunks.append(chunk)
                    if b"\n" in chunk:
                        break
            raw = b"".join(chunks).strip()
            return json.loads(raw.decode("utf-8"))
        except OSError as exc:
            last_err = exc
            if time.time() >= deadline:
                break
            # Keep the plugin "updating" while we wait so Arctic visibility
            # (NumItems>0 | IsUpdating) does not hide the row forever.
            time.sleep(0.25)
    if isinstance(last_err, TimeoutError):
        raise last_err
    if last_err is not None:
        raise OSError(str(last_err)) from last_err
    raise OSError(f"daemon socket missing: {path}")


def _fail_dir() -> None:
    # Never Dialog() from widget/plugin directory context — SIGSEGV on Back.
    try:
        xbmcplugin.endOfDirectory(HANDLE, succeeded=False, updateListing=False)
    except Exception:
        pass


def render_items(items, content: str = "videos") -> None:
    if isinstance(items, dict) and items.get("error"):
        _fail_dir()
        return

    try:
        xbmcplugin.setContent(
            HANDLE,
            content
            if content in ("movies", "episodes", "tvshows", "seasons", "videos", "sets")
            else "videos",
        )
    except Exception as exc:
        xbmc.log(f"[jellykodi] render_items setContent failed: {exc}", xbmc.LOGDEBUG)

    dir_items = []
    for it in items or []:
        try:
            url = it.get("plugin_url") or ""
            if not url:
                continue
            is_folder = bool(it.get("is_folder"))
            is_playable = bool(it.get("is_playable")) and not is_folder
            title = it.get("title") or ""
            # Do NOT pass path= into ListItem() — duplicate path with
            # addDirectoryItems has crashed Kodi 22 / Py3.14 on PreviousWindow.
            li = xbmcgui.ListItem(label=title, offscreen=True)
            art = it.get("art") or {}
            if isinstance(art, dict) and art:
                safe_art = {
                    k: v
                    for k, v in art.items()
                    if isinstance(k, str) and isinstance(v, str) and v
                }
                if safe_art:
                    li.setArt(safe_art)
            media = _SAFE_MEDIA.get(str(it.get("media_type") or "video"), "video")
            try:
                tag = li.getVideoInfoTag()
                tag.setMediaType(media)
                tag.setTitle(title)
                plot = it.get("plot") or ""
                if plot:
                    tag.setPlot(plot)
                year = int(it.get("year") or 0)
                if year > 0:
                    tag.setYear(year)
                duration = int(it.get("duration") or 0)
                if duration > 0:
                    tag.setDuration(duration)
                resume = int(it.get("resume_pos") or 0)
                if is_playable and resume > 0 and duration > resume:
                    tag.setResumePoint(float(resume), float(duration))

                streams = it.get("streams") or {}
                if isinstance(streams, dict) and streams:
                    video = streams.get("video")
                    if isinstance(video, dict):
                        v_codec = str(video.get("codec") or "")
                        v_w = int(video.get("width") or 0)
                        v_h = int(video.get("height") or 0)
                        v_aspect = float(video.get("aspect") or 0.0)
                        v_hdr = str(video.get("hdr_type") or "")
                        try:
                            tag.addVideoStream(
                                xbmc.VideoStreamDetail(
                                    width=v_w,
                                    height=v_h,
                                    codec=v_codec,
                                    aspect=v_aspect,
                                    duration=duration,
                                )
                            )
                        except Exception as exc:
                            xbmc.log(
                                f"[jellykodi] render_items addVideoStream failed: {exc}",
                                xbmc.LOGDEBUG,
                            )
                        if v_hdr:
                            li.setProperty("video.hdrtype", v_hdr)
                    audio = streams.get("audio")
                    if isinstance(audio, dict):
                        a_codec = str(audio.get("codec") or "")
                        a_ch = int(audio.get("channels") or 0)
                        a_lang = str(audio.get("language") or "")
                        try:
                            tag.addAudioStream(
                                xbmc.AudioStreamDetail(
                                    codec=a_codec,
                                    channels=a_ch,
                                    language=a_lang,
                                )
                            )
                        except Exception as exc:
                            xbmc.log(
                                f"[jellykodi] render_items addAudioStream failed: {exc}",
                                xbmc.LOGDEBUG,
                            )
            except Exception as exc:
                xbmc.log(
                    f"[jellykodi] render_items metadata failed: {exc}",
                    xbmc.LOGDEBUG,
                )

            # Rich metadata (Rating, Genres, Studios, MPAA, Cast, UniqueIDs)
            try:
                tag = li.getVideoInfoTag()
                genres = it.get("genres") or []
                if genres:
                    tag.setGenres(genres)
                studios = it.get("studios") or []
                if studios:
                    tag.setStudios(studios)
                mpaa = it.get("mpaa") or ""
                if mpaa:
                    tag.setMpaa(mpaa)
                rating = float(it.get("community_rating") or 0.0)
                if rating > 0.0:
                    tag.setRating(rating, int(it.get("votes") or 0), "default", True)
                sort_title = it.get("sort_title") or ""
                if sort_title:
                    tag.setSortTitle(sort_title)
                tagline = it.get("tagline") or ""
                if tagline:
                    tag.setTagLine(tagline)
                showtitle = it.get("series_name") or ""
                if showtitle:
                    tag.setTvShowTitle(showtitle)
                if it.get("season") is not None:
                    tag.setSeason(int(it.get("season")))
                if it.get("episode") is not None:
                    tag.setEpisode(int(it.get("episode")))

                cast_list = it.get("cast") or []
                if cast_list:
                    actors = [
                        xbmc.Actor(
                            name=c.get("name", ""),
                            role=c.get("role", ""),
                            order=int(c.get("order") or 0),
                            thumbnail=c.get("thumbnail", ""),
                        )
                        for c in cast_list
                        if c.get("name")
                    ]
                    tag.setCast(actors)
            except Exception as exc:
                xbmc.log(
                    f"[jellykodi] render_items rich metadata failed: {exc}",
                    xbmc.LOGDEBUG,
                )

            unique_ids = it.get("unique_ids") or {}
            if unique_ids and isinstance(unique_ids, dict):
                try:
                    tag = li.getVideoInfoTag()
                    tag.setUniqueIDs(unique_ids, defaultuniqueid=_default_unique_id(unique_ids))
                except Exception as exc:
                    xbmc.log(
                        f"[jellykodi] render_items unique ids failed: {exc}",
                        xbmc.LOGDEBUG,
                    )

            if media == "movie" and year > 0:
                li.setLabel2(str(year))
            elif media == "episode" and it.get("season") is not None and it.get("episode") is not None:
                s = int(it.get("season"))
                e = int(it.get("episode"))
                li.setLabel2(f"S{s:02d}E{e:02d}")

            if is_playable:
                li.setProperty("IsPlayable", "true")
            elif is_folder:
                li.setProperty("IsPlayable", "false")
                li.setProperty("IsFolder", "true")

            dir_items.append((url, li, is_folder))
        except Exception as exc:
            xbmc.log(f"[jellykodi] render_items item failed: {exc}", xbmc.LOGDEBUG)
            continue

    try:
        if dir_items:
            xbmcplugin.addDirectoryItems(HANDLE, dir_items, len(dir_items))
        try:
            xbmcplugin.addSortMethod(HANDLE, xbmcplugin.SORT_METHOD_UNSORTED)
        except Exception as exc:
            xbmc.log(f"[jellykodi] render_items addSortMethod failed: {exc}", xbmc.LOGDEBUG)
        # Never cacheToDisc — empty boot listings stick forever.
        xbmcplugin.endOfDirectory(
            HANDLE,
            cacheToDisc=False,
            succeeded=True,
            updateListing=False,
        )
    except Exception as exc:
        xbmc.log(f"[jellykodi] render_items endOfDirectory failed: {exc}", xbmc.LOGDEBUG)
        _fail_dir()


def _widget_content(widget_type: str) -> str:
    t = (widget_type or "").lower()
    if t in ("continue_watching", "resume"):
        return "videos"
    if "episode" in t or t in ("next_up", "tv_next_up"):
        return "episodes"
    if "show" in t or "series" in t:
        return "tvshows"
    if "collection" in t:
        return "sets"
    if "movie" in t:
        return "movies"
    return "videos"


def render_widget(widget_type: str) -> None:
    try:
        items = ipc_call(f"WIDGET {widget_type}")
    except (OSError, TimeoutError, json.JSONDecodeError, ValueError):
        _fail_dir()
        return
    render_items(items, content=_widget_content(widget_type))


def render_browse(params: dict) -> None:
    browse_type = str(params.get("type") or "").strip().lower()
    start = _page_int(params, "start", 0)
    limit = min(_page_int(params, "limit", _BROWSE_DEFAULT_LIMIT), _BROWSE_MAX_LIMIT)
    if limit <= 0:
        limit = _BROWSE_DEFAULT_LIMIT
    if browse_type == "collections":
        command = f"BROWSE collections {start} {limit}"
    elif browse_type == "favorites":
        kind = str(params.get("kind") or "all").strip().lower() or "all"
        command = f"BROWSE favorites {kind} {start} {limit}"
    elif browse_type == "library":
        item_id = str(params.get("id") or "").strip()
        if not item_id:
            _fail_dir()
            return
        kind_token = str(params.get("kind") or "").strip().lower() or "-"
        command = f"BROWSE library {item_id} {kind_token} {start} {limit}"
    else:
        item_id = str(params.get("id") or "").strip()
        if not item_id:
            _fail_dir()
            return
        command = f"BROWSE {item_id}"
    try:
        items = ipc_call(command, timeout=30.0)
    except (OSError, TimeoutError, json.JSONDecodeError, ValueError):
        _fail_dir()
        return
    content = "videos"
    if isinstance(items, list) and items:
        media_types = {str(x.get("media_type") or "") for x in items}
        if len(media_types) == 1:
            mt = next(iter(media_types))
            content = {
                "movie": "movies",
                "episode": "episodes",
                "season": "seasons",
                "tvshow": "tvshows",
                "set": "sets",
            }.get(mt, "videos")
    render_items(items, content=content)


_BROWSE_DEFAULT_LIMIT = 100
_BROWSE_MAX_LIMIT = 200


def _page_int(params: dict, key: str, default: int) -> int:
    try:
        value = int(str(params.get(key) or "").strip())
    except (TypeError, ValueError):
        return default
    return value if value >= 0 else default


def _plugin_url(**params) -> str:
    return "plugin://plugin.video.jellykodi/?" + urlencode(params)


def _render_menu(entries) -> None:
    try:
        xbmcplugin.setContent(HANDLE, "files")
    except Exception as exc:
        xbmc.log(f"[jellykodi] render_menu setContent failed: {exc}", xbmc.LOGDEBUG)
    dir_items = []
    for title, url in entries:
        if not url:
            continue
        li = xbmcgui.ListItem(label=title, offscreen=True)
        li.setProperty("IsPlayable", "false")
        li.setProperty("IsFolder", "true")
        dir_items.append((url, li, True))
    try:
        if dir_items:
            xbmcplugin.addDirectoryItems(HANDLE, dir_items, len(dir_items))
        try:
            xbmcplugin.addSortMethod(HANDLE, xbmcplugin.SORT_METHOD_UNSORTED)
        except Exception as exc:
            xbmc.log(f"[jellykodi] render_menu addSortMethod failed: {exc}", xbmc.LOGDEBUG)
        xbmcplugin.endOfDirectory(
            HANDLE,
            cacheToDisc=False,
            succeeded=True,
            updateListing=False,
        )
    except Exception as exc:
        xbmc.log(f"[jellykodi] render_menu endOfDirectory failed: {exc}", xbmc.LOGDEBUG)
        _fail_dir()


def _library_failure(reason: str) -> tuple[list[tuple[str, str]], bool]:
    xbmc.log(f"[jellykodi] library discovery failed: {reason}", xbmc.LOGWARNING)
    return [], True


def _library_entries() -> tuple[list[tuple[str, str]], bool]:
    try:
        views = ipc_call("LIBRARIES", timeout=20.0, wait_daemon=8.0)
    except TimeoutError:
        return _library_failure("timeout")
    except json.JSONDecodeError:
        return _library_failure("invalid response")
    except ValueError:
        return _library_failure("invalid response")
    except OSError:
        return _library_failure("daemon unavailable")
    except Exception:
        return _library_failure("lookup failed")
    if isinstance(views, dict):
        return _library_failure("daemon error")
    if not isinstance(views, list):
        return _library_failure("unexpected response")
    entries = []
    for view in views:
        if not isinstance(view, dict):
            continue
        view_id = str(view.get("id") or "").strip()
        name = str(view.get("name") or "").strip()
        if view_id and name:
            entries.append(
                (name, _plugin_url(mode="browse", type="library", id=view_id))
            )
    return entries, False


def _favorites_entries() -> list[tuple[str, str]]:
    return [
        ("All", _plugin_url(mode="browse", type="favorites", kind="all")),
        ("Movies", _plugin_url(mode="browse", type="favorites", kind="movies")),
        ("Shows", _plugin_url(mode="browse", type="favorites", kind="shows")),
        ("Collections", _plugin_url(mode="browse", type="favorites", kind="collections")),
    ]


def render_menu(menu: str = "") -> None:
    if (menu or "").strip().lower() == "favorites":
        _render_menu(_favorites_entries())
        return
    entries, libraries_failed = _library_entries()
    if libraries_failed:
        entries.append(
            ("Libraries unavailable (retry)", _plugin_url(mode="menu", menu="root"))
        )
    entries.extend(
        [
            ("All Collections", _plugin_url(mode="browse", type="collections")),
            ("Favorites", _plugin_url(mode="menu", menu="favorites")),
            ("Recently Added", _plugin_url(mode="widget", type="recent_all")),
            ("Continue Watching", _plugin_url(mode="widget", type="continue_watching")),
            ("Next Up", _plugin_url(mode="widget", type="next_up")),
            ("Search", _plugin_url(mode="search")),
        ]
    )
    _render_menu(entries)


def _default_unique_id(unique_ids: dict) -> str:
    for key in ("imdb", "tvdb", "tmdb"):
        if unique_ids.get(key):
            return key
    return next(iter(unique_ids))


def _apply_source(play: dict, selected: dict) -> None:
    if selected.get("stream_url"):
        play["stream_url"] = selected["stream_url"]
    if selected.get("id"):
        play["media_source_id"] = selected["id"]
    if "subtitles" in selected:
        play["subtitles"] = selected["subtitles"]
    if "streams" in selected:
        play["streams"] = selected["streams"]
    if selected.get("play_method"):
        play["play_method"] = selected["play_method"]


def _episode_art(obj: dict) -> dict:
    art = {
        "tvshow.poster": obj.get("show_poster") or "",
        "thumb": obj.get("thumb") or "",
        "tvshow.fanart": obj.get("show_fanart") or "",
        "tvshow.landscape": obj.get("show_landscape") or "",
        "tvshow.clearart": obj.get("show_clearart") or "",
        "tvshow.clearlogo": obj.get("show_clearlogo") or "",
    }
    return {key: value for key, value in art.items() if value}


def _upnext_episode(obj: dict, episode_id: str = "") -> dict:
    return {
        "episodeid": episode_id or obj.get("id") or "",
        "tvshowid": obj.get("series_name") or "",
        "title": obj.get("title") or "",
        "art": _episode_art(obj),
        "plot": obj.get("plot") or "",
        "showtitle": obj.get("series_name") or "",
        "playcount": int(obj.get("play_count") or 0),
        "season": int(obj.get("season") or 0),
        "episode": int(obj.get("episode") or 0),
        "rating": float(obj.get("rating") or 0.0),
        "firstaired": str(obj.get("premiered") or "")[:10],
        "runtime": int(obj.get("runtime") or obj.get("duration_secs") or 0),
    }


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


def _account_keys_match(source: str, current: str) -> bool:
    if source == current:
        return True
    if not source or not current:
        return False
    source_identity, _, source_user = source.rpartition("|")
    current_identity, _, current_user = current.rpartition("|")
    if not source_identity or not current_identity:
        return False
    if not source_user or source_user != current_user:
        return False
    return source_identity.startswith("endpoint:") or current_identity.startswith(
        "endpoint:"
    )


def _upnext_payload_blob(play: dict, prefer_name: str, prefer_tier, prefer_hdr: str) -> str:
    nxt = play.get("next_episode") or {}
    if not isinstance(nxt, dict) or not nxt.get("id"):
        return ""
    next_id = nxt.get("id")
    tier_int = int(prefer_tier or 0)
    account_key = str(play.get("account_key") or "")
    current = _upnext_episode(play, play.get("item_id") or "")
    current["runtime"] = int(play.get("duration_secs") or 0)
    payload = {
        "current_episode": current,
        "next_episode": _upnext_episode(nxt),
        "play_url": _sticky_play_url(
            next_id,
            prefer_name or "",
            tier_int if tier_int else "",
            prefer_hdr or "",
            account_key,
        ),
        "play_info": {
            "item_id": next_id,
            "auto_resume": False,
            "force_transcode": False,
            "prefer_name": prefer_name or "",
            "prefer_tier": tier_int,
            "prefer_hdr": prefer_hdr or "",
            "account_key": account_key,
        },
    }
    try:
        return json.dumps(payload).encode("utf-8").hex()
    except Exception as exc:
        xbmc.log(f"[jellykodi] up next payload build failed: {exc}", xbmc.LOGWARNING)
        return ""


def resolve_play(item_id: str) -> None:
    xbmc.log(f"[jellykodi] resolve_play ENTER item_id={item_id} sys.argv={sys.argv}", xbmc.LOGINFO)
    if not item_id:
        xbmcplugin.setResolvedUrl(HANDLE, False, xbmcgui.ListItem())
        return
    try:
        params = {}
        if len(sys.argv) > 2:
            params = dict(parse_qsl(sys.argv[2].lstrip("?")))
        source = params.get("source", "")
        account_key = params.get("account_key") or ""
        auto_version = params.get("auto_version") == "true"
        prefer_name = params.get("prefer_name") or ""
        prefer_tier = params.get("prefer_tier") or ""
        prefer_hdr = params.get("prefer_hdr") or ""
        parts = ["PLAY", item_id]
        if source or account_key:
            parts.append(source or "-")
        if account_key:
            parts.append(account_key)
        play_cmd = " ".join(parts)
        play = ipc_call(play_cmd, timeout=30.0, wait_daemon=10.0)
    except (OSError, TimeoutError, json.JSONDecodeError, ValueError) as exc:
        try:
            xbmcgui.Dialog().notification(
                "JellyKodi", f"Play failed: {exc}", xbmcgui.NOTIFICATION_ERROR, 4000
            )
        except Exception:
            pass
        xbmcplugin.setResolvedUrl(HANDLE, False, xbmcgui.ListItem())
        return

    if not isinstance(play, dict) or play.get("error") or not play.get("stream_url"):
        err = play.get("error") if isinstance(play, dict) else "bad play response"
        try:
            xbmcgui.Dialog().notification(
                "JellyKodi", str(err), xbmcgui.NOTIFICATION_ERROR, 4000
            )
        except Exception:
            pass
        xbmcplugin.setResolvedUrl(HANDLE, False, xbmcgui.ListItem())
        return

    source_account_key = params.get("account_key") or ""
    current_account_key = str(play.get("account_key") or "")
    if (
        source_account_key
        and current_account_key
        and not _account_keys_match(source_account_key, current_account_key)
    ):
        xbmc.log(
            f"[jellykodi] resolve_play rejected stale account source={source_account_key} current={current_account_key}",
            xbmc.LOGWARNING,
        )
        try:
            xbmcgui.Dialog().notification(
                "JellyKodi",
                "Playback cancelled: account changed",
                xbmcgui.NOTIFICATION_INFO,
                4000,
            )
        except Exception:
            pass
        xbmcplugin.setResolvedUrl(HANDLE, False, xbmcgui.ListItem())
        return

    avail = play.get("available_sources") or []
    if not source and len(avail) > 1:
        selected = _match_sticky(avail, prefer_name, prefer_tier, prefer_hdr) if auto_version else None
        if selected is None and ADDON.getSetting("version_prompt") != "false":
            labels = [s.get("name") or s.get("id") or "Version" for s in avail]
            choice = xbmcgui.Dialog().select("Choose Version", labels)
            if choice < 0:
                xbmcplugin.setResolvedUrl(HANDLE, False, xbmcgui.ListItem())
                return
            selected = avail[choice]
        elif selected is None and auto_version:
            selected = avail[0]
        if selected:
            _apply_source(play, selected)

    resume_pos = int(play.get("resume_pos_secs") or 0)
    duration = int(play.get("duration_secs") or 0)
    start_offset = 0

    xbmc.log(
        f"[jellykodi] resolve_play parsed: resume_pos={resume_pos} duration={duration} argv={sys.argv}",
        xbmc.LOGINFO,
    )

    # Up Next and the end-of-playback fallback pass resume=false so playback starts at 0.
    if params.get("resume") == "false":
        start_offset = 0
        xbmc.log("[jellykodi] resolve_play resume=false -> start_offset=0", xbmc.LOGINFO)
    # If Kodi native library already prompted and passed resume:true, resume directly.
    elif len(sys.argv) > 3 and "resume:true" in sys.argv[3]:
        start_offset = resume_pos
        xbmc.log(f"[jellykodi] resolve_play explicit resume:true -> start_offset={start_offset}", xbmc.LOGINFO)
    # Otherwise, for widget clicks (where Kodi passes resume:false by default without prompting), prompt the user:
    elif resume_pos > 0 and ADDON.getSetting("resume_prompt") == "false":
        start_offset = resume_pos
    elif resume_pos > 0:
        mins, secs = divmod(resume_pos, 60)
        hours, mins = divmod(mins, 60)
        time_str = f"{hours}:{mins:02d}:{secs:02d}" if hours else f"{mins}:{secs:02d}"
        xbmc.log(f"[jellykodi] resolve_play prompting resume at {time_str}", xbmc.LOGINFO)
        choice = xbmcgui.Dialog().select("Resume", [f"Resume from {time_str}", "Play from beginning"])
        xbmc.log(f"[jellykodi] resolve_play user choice={choice}", xbmc.LOGINFO)
        if choice == -1:  # Cancelled / Back
            xbmcplugin.setResolvedUrl(HANDLE, False, xbmcgui.ListItem())
            return
        start_offset = resume_pos if choice == 0 else 0
    else:
        xbmc.log(f"[jellykodi] resolve_play no resume point (resume_pos={resume_pos})", xbmc.LOGINFO)

    li = xbmcgui.ListItem(path=play["stream_url"], offscreen=True)
    li.setProperty("IsPlayable", "true")
    li.setProperty("StartOffset", str(start_offset))

    # Video Info Tag on resolved ListItem for OSD display
    try:
        tag = li.getVideoInfoTag()
        tag.setTitle(play.get("title") or "")
        tag.setMediaType(play.get("media_type") or "video")
        if play.get("plot"):
            tag.setPlot(play["plot"])
        if play.get("year"):
            tag.setYear(int(play["year"]))
        if duration > 0:
            tag.setDuration(duration)
        if play.get("media_type") == "episode":
            if play.get("series_name"):
                tag.setTvShowTitle(play.get("series_name"))
            if play.get("season") is not None:
                tag.setSeason(int(play.get("season")))
            if play.get("episode") is not None:
                tag.setEpisode(int(play.get("episode")))
    except Exception as exc:
        xbmc.log(f"[jellykodi] resolve_play infotag failed: {exc}", xbmc.LOGWARNING)
    unique_ids = play.get("unique_ids") or {}
    if isinstance(unique_ids, dict) and unique_ids:
        try:
            li.getVideoInfoTag().setUniqueIDs(unique_ids, defaultuniqueid=_default_unique_id(unique_ids))
        except Exception as exc:
            xbmc.log(f"[jellykodi] resolve_play unique ids failed: {exc}", xbmc.LOGWARNING)
    try:
        tag = li.getVideoInfoTag()
        rating = float(play.get("rating") or 0.0)
        if rating > 0.0:
            tag.setRating(rating, int(play.get("votes") or 0), "default", True)
        if start_offset > 0:
            tag.setResumePoint(float(start_offset), float(duration))
        elif duration > 0:
            tag.setResumePoint(0.0, float(duration))
    except Exception as exc:
        xbmc.log(f"[jellykodi] resolve_play resume point failed: {exc}", xbmc.LOGWARNING)

    # Add stream tracks for Player OSD Track Selector
    streams = play.get("streams") or {}
    if isinstance(streams, dict):
        for vt in streams.get("video") or []:
            try:
                tag.addVideoStream(
                    xbmc.VideoStreamDetail(
                        width=int(vt.get("width") or 0),
                        height=int(vt.get("height") or 0),
                        aspect=float(vt.get("aspect") or 1.78),
                        duration=duration,
                        codec=vt.get("codec", ""),
                    )
                )
                hdr = vt.get("hdr_type")
                if hdr:
                    li.setProperty("video.hdrtype", str(hdr))
            except Exception as exc:
                xbmc.log(
                    f"[jellykodi] resolve_play addVideoStream failed: {exc}",
                    xbmc.LOGDEBUG,
                )
        for at in streams.get("audio") or []:
            try:
                tag.addAudioStream(
                    xbmc.AudioStreamDetail(
                        codec=at.get("codec", ""),
                        channels=int(at.get("channels") or 2),
                        language=at.get("language", ""),
                    )
                )
            except Exception as exc:
                xbmc.log(
                    f"[jellykodi] resolve_play addAudioStream failed: {exc}",
                    xbmc.LOGDEBUG,
                )
        for st in streams.get("subtitle") or []:
            try:
                tag.addSubtitleStream(
                    xbmc.SubtitleStreamDetail(
                        language=st.get("language", ""),
                    )
                )
            except Exception as exc:
                xbmc.log(
                    f"[jellykodi] resolve_play addSubtitleStream failed: {exc}",
                    xbmc.LOGDEBUG,
                )

    # External Subtitles (Option 1: direct URL streaming for text formats only)
    subs = []
    for s in play.get("subtitles") or []:
        url = ""
        codec = ""
        if isinstance(s, dict):
            url = s.get("url") or ""
            codec = (s.get("codec") or "").lower()
        elif isinstance(s, str):
            url = s
        if not url:
            continue
        # Never feed graphic/bitmap subtitles to Kodi's setSubtitles — causes 20-30s curl freeze
        if codec in ("pgs", "pgssub", "dvdsub", "dvd_subtitle", "dvb_subtitle", "vobsub"):
            continue
        url_lower = url.lower()
        if any(b in url_lower for b in [".pgssub", ".pgs", ".dvdsub", ".vobsub"]):
            continue
        subs.append(url)

    if subs:
        try:
            li.setSubtitles(subs)
        except Exception as exc:
            xbmc.log(f"[jellykodi] resolve_play setSubtitles failed: {exc}", xbmc.LOGDEBUG)

    chosen = next((s for s in avail if s.get("id") == play.get("media_source_id")), None)
    version_name = (chosen or {}).get("name") or ""
    version_tier = (chosen or {}).get("tier")
    version_hdr = (chosen or {}).get("hdr") or ""
    upnext_blob = _upnext_payload_blob(play, version_name, version_tier, version_hdr)
    # Carry the account identity returned with the PLAY response unchanged; the
    # config on disk may already belong to a newly saved setup while a version or
    # resume picker is open.
    account_key = str(play.get("account_key") or "")
    try:
        win = xbmcgui.Window(10000)
        win.setProperty("jellykodi.account_key", account_key)
        win.setProperty("jellykodi.item_id", play.get("item_id") or item_id)
        win.setProperty("jellykodi.media_source_id", play.get("media_source_id") or "")
        win.setProperty("jellykodi.play_session_id", play.get("play_session_id") or "")
        win.setProperty("jellykodi.play_method", play.get("play_method") or "DirectPlay")
        win.setProperty("jellykodi.duration", str(duration))
        win.setProperty("jellykodi.start_offset", str(start_offset))
        win.setProperty("jellykodi.intro_start", str(play.get("intro_start_secs") or 0))
        win.setProperty("jellykodi.intro_end", str(play.get("intro_end_secs") or 0))
        win.setProperty("jellykodi.series_id", play.get("series_id") or "")
        nxt = play.get("next_episode") or {}
        if isinstance(nxt, dict) and nxt.get("id"):
            win.setProperty("jellykodi.next_media_type", "Video")
        else:
            win.clearProperty("jellykodi.next_media_type")
        win.setProperty("jellykodi.version_name", version_name)
        win.setProperty("jellykodi.version_tier", "" if version_tier is None else str(version_tier))
        win.setProperty("jellykodi.version_hdr", version_hdr)
        if upnext_blob:
            win.setProperty("jellykodi.upnext_payload", upnext_blob)
        else:
            win.clearProperty("jellykodi.upnext_payload")
    except Exception as exc:
        xbmc.log(f"[jellykodi] resolve_play window properties failed: {exc}", xbmc.LOGWARNING)

    xbmcplugin.setResolvedUrl(HANDLE, True, li)


def run_search(query: str = "") -> None:
    term = (query or "").strip()
    if not term:
        kb = xbmc.Keyboard("", "JellyKodi Search")
        kb.doModal()
        if not kb.isConfirmed():
            _fail_dir()
            return
        term = (kb.getText() or "").strip()
    if not term:
        _fail_dir()
        return
    try:
        items = ipc_call(f"SEARCH {term}", timeout=30.0)
    except (OSError, TimeoutError, json.JSONDecodeError, ValueError):
        _fail_dir()
        return
    render_items(items, content="videos")


def _notify_action(command: str, ok_text: str) -> None:
    try:
        resp = ipc_call(command, timeout=30.0, wait_daemon=5.0)
        if isinstance(resp, dict) and resp.get("error"):
            raise RuntimeError(str(resp["error"]))
        xbmcgui.Dialog().notification("JellyKodi", ok_text, xbmcgui.NOTIFICATION_INFO, 3000)
    except Exception as exc:
        try:
            xbmcgui.Dialog().notification("JellyKodi", str(exc), xbmcgui.NOTIFICATION_ERROR, 4000)
        except Exception as notify_exc:
            xbmc.log(
                f"[jellykodi] _notify_action notification failed: {notify_exc}",
                xbmc.LOGDEBUG,
            )
    try:
        xbmcplugin.endOfDirectory(HANDLE)
    except Exception as exc:
        xbmc.log(f"[jellykodi] _notify_action endOfDirectory failed: {exc}", xbmc.LOGDEBUG)


def _apply_server_settings() -> None:
    try:
        def _confirm_rebuild() -> bool:
            return bool(
                xbmcgui.Dialog().yesno(
                    "JellyKodi",
                    "Existing library belongs to another server or user. "
                    "The current Kodi library and map are left in place until a "
                    "full resync from the new server succeeds.\n\nContinue?",
                )
            )

        addon_config.apply_addon_settings(
            addon=ADDON,
            invalidate_token_cache=True,
            confirm_rebuild=_confirm_rebuild,
        )
        addon_config.request_restart(ADDON)
        xbmcgui.Dialog().notification(
            "JellyKodi", "Server settings saved", xbmcgui.NOTIFICATION_INFO, 3000
        )
    except addon_config.RebuildConfirmationCancelled:
        try:
            xbmcgui.Dialog().notification(
                "JellyKodi", "Server settings not changed", xbmcgui.NOTIFICATION_INFO, 3000
            )
        except Exception:
            pass
    except Exception as exc:
        try:
            xbmcgui.Dialog().notification(
                "JellyKodi", str(exc), xbmcgui.NOTIFICATION_ERROR, 4000
            )
        except Exception:
            pass
    try:
        xbmcplugin.endOfDirectory(HANDLE)
    except Exception:
        pass


def _ensure_setup_complete() -> bool:
    """Return True when addon config is complete; otherwise notify once and fail the directory."""
    try:
        cfg = addon_config.load_config(addon=ADDON)
    except addon_config.ConfigError as exc:
        xbmc.log(f"[jellykodi] config unreadable: {exc}", xbmc.LOGERROR)
        cfg = {}
    if not addon_config.config_complete(cfg):
        show_notice = True
        try:
            win = xbmcgui.Window(10000)
            if win.getProperty("jellykodi.setup_notified"):
                show_notice = False
            else:
                win.setProperty("jellykodi.setup_notified", "1")
        except Exception:
            pass
        if show_notice:
            try:
                xbmcgui.Dialog().notification(
                    "JellyKodi",
                    "Finish setup in Settings -> Jellyfin -> Setup wizard",
                    xbmcgui.NOTIFICATION_INFO,
                    5000,
                )
            except Exception:
                pass
        _fail_dir()
        return False
    return True


def main() -> None:
    params = dict(parse_qsl(sys.argv[2].lstrip("?"))) if len(sys.argv) > 2 else {}
    mode = params.get("mode", "")
    if not mode:
        mode = "widget" if params.get("type") else "root"
    if mode == "play":
        resolve_play(params.get("id", ""))
    elif mode in ("root", "menu"):
        if not _ensure_setup_complete():
            return
        render_menu(params.get("menu", ""))
    elif mode == "browse":
        render_browse(params)
    elif mode == "search":
        run_search(params.get("q", ""))
    elif mode == "status":
        try:
            st = ipc_call("STATUS", timeout=2.0, wait_daemon=5.0)
            xbmcgui.Dialog().ok("JellyKodi status", json.dumps(st, indent=2)[:3500])
        except Exception as exc:
            try:
                xbmcgui.Dialog().ok("JellyKodi status", f"offline: {exc}")
            except Exception:
                pass
        try:
            xbmcplugin.endOfDirectory(HANDLE)
        except Exception:
            pass
    elif mode == "refresh_widgets":
        _notify_action("REFRESH_WIDGETS", "Widgets refreshed")
    elif mode == "reload_skin":
        xbmc.executebuiltin("ReloadSkin()")
        try:
            xbmcplugin.endOfDirectory(HANDLE)
        except Exception:
            pass
    elif mode == "apply_settings":
        _apply_server_settings()
    elif mode == "setup_wizard":
        import setup_wizard

        setup_wizard.run_wizard()
        try:
            xbmcplugin.endOfDirectory(HANDLE)
        except Exception:
            pass
    elif mode == "played":
        _notify_action(f"PLAYED {params.get('id', '')}", "Marked watched")
    elif mode == "favorite":
        _notify_action(f"FAVORITE {params.get('id', '')}", "Favorite updated")
    elif mode == "resync":
        try:
            resp = ipc_call("RESYNC", timeout=2.0, wait_daemon=5.0)
            if not isinstance(resp, dict):
                resp = {}
            if resp.get("already_running"):
                msg = "Resync already running"
            elif resp.get("already_pending"):
                msg = "Resync already queued"
            else:
                msg = "Full resync queued"
            xbmcgui.Dialog().notification(
                "JellyKodi", msg, xbmcgui.NOTIFICATION_INFO, 3000
            )
        except Exception as exc:
            try:
                xbmcgui.Dialog().notification(
                    "JellyKodi", str(exc), xbmcgui.NOTIFICATION_ERROR, 4000
                )
            except Exception:
                pass
        try:
            xbmcplugin.endOfDirectory(HANDLE)
        except Exception:
            pass
    else:
        if not _ensure_setup_complete():
            return
        render_widget(params.get("type", "continue_watching"))


if __name__ == "__main__":
    try:
        main()
    except Exception:
        _fail_dir()
