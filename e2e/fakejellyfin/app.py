"""Stateful fake Jellyfin 12 server (aiohttp) for the e2e harness.

Implements the Jellyfin 12 endpoints the sidecar speaks (see the Task 3 brief),
a WebSocket at ``/socket``, the KodiSyncQueue plugin routes, and an admin
control plane under ``/__admin/*`` (admin.py).  Faults (faults.py) apply in the
middleware before the handler.

Auth contract: a request without an ``Authorization`` header is accepted (the
fake is pointed at by tools that do not authenticate); a request that *presents*
an ``Authorization`` header which is not ``MediaBrowser … Token="…"`` is
rejected with 401 — the Jellyfin 12 auth regression guard.
"""

from __future__ import annotations

import asyncio
import copy
import json
import re
import struct
import threading
import zlib

from aiohttp import WSMsgType, web

from .admin import FAKE_KEY, setup_admin
from .faults import FaultModel
from .library import Library

_MEDIA_BROWSER_RE = re.compile(r"^MediaBrowser\b")
# Match the complete `Token` parameter, not the `Token` suffix in
# `X-Emby-Token` (a parameter boundary is required before the name).
_TOKEN_RE = re.compile(r'(?<![-\w])Token="([^"]+)"')
_LEGACY_TOKEN_RE = re.compile(r'(?<![-\w])(?:X-Emby-Token|api_key|ApiKey)\s*=', re.IGNORECASE)


def _valid_auth(header: str) -> bool:
    if not _MEDIA_BROWSER_RE.match(header):
        return False
    return any(token.strip() for token in _TOKEN_RE.findall(header))


def _public_auth_ok(header: str) -> bool:
    return bool(_MEDIA_BROWSER_RE.match(header)) and not _LEGACY_TOKEN_RE.search(header)


def _make_png_1x1() -> bytes:
    def chunk(tag: bytes, data: bytes) -> bytes:
        return (
            struct.pack(">I", len(data))
            + tag
            + data
            + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
        )

    header = struct.pack(">IIBBBBB", 1, 1, 8, 6, 0, 0, 0)  # 1x1 RGBA
    pixels = zlib.compress(b"\x00\x00\x00\x00\x00")  # one filter byte + one pixel
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", pixels) + chunk(b"IEND", b"")


_PNG_1X1 = _make_png_1x1()

_SRT_TINY = b"1\n00:00:00,000 --> 00:00:01,000\nJF subtitle\n"
_VTT_TINY = b"WEBVTT\n\n00:00.000 --> 00:01.000\nJF subtitle\n"


class FakeJellyfin:
    """One running fake server instance (see :func:`start_fake`).

    The aiohttp server runs on a dedicated thread with its own event loop so the
    caller's loop is free to make blocking calls against ``base_url`` (the e2e
    tests use plain ``urllib`` inside coroutines).  Cross-thread entry points
    (``push_ws``, ``close``) marshal onto the server loop.
    """

    def __init__(self, library: Library, bind_host: str = "127.0.0.1",
                 enable_admin: bool = True):
        self.base_url = ""
        self._bind_host = bind_host
        self._enable_admin = enable_admin
        self.requests: list[dict] = []
        self.ws_messages: list[dict] = []
        self.session_reports: list[dict] = []
        self.active_encodings: dict[str, dict] = {}
        self.library = library
        self.faults = FaultModel()
        self._runner: web.AppRunner | None = None
        self._websockets: set[web.WebSocketResponse] = set()
        self._ws_transports: dict = {}
        self._ws_queue: asyncio.Queue[str] = asyncio.Queue()
        self._dispatcher: asyncio.Task | None = None
        self._ps_counter = 0
        self._closed = False
        self._thread: threading.Thread | None = None
        self._server_loop: asyncio.AbstractEventLoop | None = None
        self._ready = threading.Event()
        self._startup_error: BaseException | None = None
        self.auth_enforced: bool = False
        self.auth_username: str = ""
        self.auth_app_password: str = ""
        self.auth_user_id: str = "u1"
        self.valid_tokens: set[str] = set()
        self._token_counter: int = 0
        self.server_id: str = "jf-server"
        self.quick_connect: dict[str, dict] = {}
        self._quick_connect_counter: int = 0
        self.quick_connect_auto_authorize: bool = False

    def mint_token(self) -> str:
        self._token_counter += 1
        token = f"e2e-minted-{self._token_counter}"
        self.valid_tokens.add(token)
        return token

    def auth_state(self) -> dict:
        return {
            "enforced": self.auth_enforced,
            "username": self.auth_username,
            "user_id": self.auth_user_id,
            "valid_tokens": sorted(self.valid_tokens),
        }

    @property
    def ws_client_count(self) -> int:
        return len(self._websockets)

    def push_ws(self, message: dict) -> None:
        """Broadcast a server→client WS message to connected clients.

        Fire-and-forget and thread-safe: the message is enqueued onto the server
        loop, so this works from sync test code or any thread while the fake runs.
        """
        payload = json.dumps(message)
        loop = self._server_loop
        if loop is not None and loop.is_running():
            loop.call_soon_threadsafe(self._ws_queue.put_nowait, payload)
        else:
            self._ws_queue.put_nowait(payload)

    def set_fault(
        self,
        path_needle: str,
        status: int | None = None,
        delay_ms: int | None = None,
        gate: bool = False,
    ):
        return self.faults.set(path_needle, status=status, delay_ms=delay_ms, gate=gate)

    async def close_ws_clients(self) -> int:
        """Force-close every connected WebSocket as a dropped socket (Task 9).

        Closing the underlying transport sends a TCP FIN with no WebSocket
        CLOSE frame, so the client's read fails like a lost connection (its
        reconnect path) instead of completing the close handshake.  Driven by
        ``POST /__admin/ws/close``.
        """
        closed = 0
        for ws in list(self._websockets):
            transport = self._ws_transports.pop(ws, None)
            self._websockets.discard(ws)
            if transport is not None:
                transport.close()
            else:
                await ws.close()
            closed += 1
        return closed

    def clear_faults(self) -> None:
        self.faults.clear()

    def reset(self) -> None:
        """Full reset: pristine library, no faults, empty request/WS logs."""
        self.library.reset()
        self.clear_faults()
        self.requests.clear()
        self.ws_messages.clear()
        self.session_reports.clear()
        self.active_encodings.clear()
        self.auth_enforced = False
        self.auth_username = ""
        self.auth_app_password = ""
        self.auth_user_id = "u1"
        self.valid_tokens.clear()
        self._token_counter = 0
        self.server_id = "jf-server"
        self.quick_connect.clear()
        self._quick_connect_counter = 0
        self.quick_connect_auto_authorize = False

    def next_play_session_id(self, item_id: str) -> str:
        self._ps_counter += 1
        return f"jf-ps-{item_id}-{self._ps_counter}"

    async def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        loop = self._server_loop
        if loop is not None and loop.is_running():
            loop.call_soon_threadsafe(self._stop_server)
        if self._thread is not None:
            await asyncio.get_running_loop().run_in_executor(None, self._thread.join, 30)

    def _stop_server(self) -> None:
        asyncio.create_task(self._shutdown())

    async def _shutdown(self) -> None:
        if self._dispatcher is not None:
            self._dispatcher.cancel()
            try:
                await self._dispatcher
            except asyncio.CancelledError:
                pass
        for ws in list(self._websockets):
            await ws.close()
        if self._runner is not None:
            await self._runner.cleanup()
        self._server_loop.stop()

    async def _dispatch_ws(self) -> None:
        while True:
            payload = await self._ws_queue.get()
            for ws in list(self._websockets):
                try:
                    await ws.send_str(payload)
                except (ConnectionError, RuntimeError):
                    self._websockets.discard(ws)

    def _serve(self) -> None:
        """Thread target: own event loop + aiohttp server."""
        loop = asyncio.new_event_loop()
        asyncio.set_event_loop(loop)
        self._server_loop = loop
        try:
            loop.run_until_complete(self._start_server())
        except BaseException as exc:  # noqa: BLE001 - surfaced to start_fake
            self._startup_error = exc
            self._ready.set()
            loop.close()
            return
        self._ready.set()
        try:
            loop.run_forever()
        finally:
            pending = asyncio.all_tasks(loop)
            for task in pending:
                task.cancel()
            loop.run_until_complete(asyncio.gather(*pending, return_exceptions=True))
            loop.close()

    async def _start_server(self) -> None:
        app = web.Application(middlewares=[_middleware(self)])
        app.add_routes(_routes())
        app[FAKE_KEY] = self
        if self._enable_admin:
            setup_admin(app, self)
        runner = web.AppRunner(app, access_log=None)
        await runner.setup()
        site = web.TCPSite(runner, self._bind_host, 0)
        await site.start()
        self.base_url = f"http://{self._bind_host}:{runner.addresses[0][1]}"
        self._runner = runner
        self._dispatcher = asyncio.create_task(self._dispatch_ws())


async def start_fake(library: Library, bind_host: str = "127.0.0.1",
                     enable_admin: bool = True) -> FakeJellyfin:
    """Start the fake server on an ephemeral port and return its handle.

    ``bind_host`` defaults to loopback; the Kodi container tier binds the
    Docker bridge gateway so the container can reach the fake without host
    networking (and without exposing it to the LAN). ``enable_admin=False``
    omits the unauthenticated ``/__admin`` control plane for tiers that expose
    the listener to a candidate under test.

    The server runs on a dedicated daemon thread; the returned handle is safe to
    use from the caller's thread/loop, including blocking HTTP calls.
    """
    fake = FakeJellyfin(library, bind_host=bind_host, enable_admin=enable_admin)
    thread = threading.Thread(target=fake._serve, name="fake-jellyfin", daemon=True)
    fake._thread = thread
    thread.start()
    while not fake._ready.is_set():
        if fake._startup_error is not None:
            raise fake._startup_error
        await asyncio.sleep(0.002)
    if fake._startup_error is not None:
        raise fake._startup_error
    return fake


def _fake(request: web.Request) -> FakeJellyfin:
    return request.app[FAKE_KEY]


def _extract_device_id(request: web.Request) -> str:
    auth = request.headers.get("Authorization") or ""
    match = re.search(r'DeviceId="([^"]+)"', auth)
    return match.group(1) if match else ""


def _extract_token(request: web.Request) -> str | None:
    auth = request.headers.get("Authorization")
    if auth:
        tokens = [t.strip() for t in _TOKEN_RE.findall(auth) if t.strip()]
        if tokens:
            return tokens[0]
    api_key = request.query.get("ApiKey", "").strip()
    return api_key or None


def _middleware(fake: FakeJellyfin):
    @web.middleware
    async def middleware(request: web.Request, handler):
        # /__admin/* is out-of-band harness traffic ("never hit by the sidecar"),
        # so it is exempt from the request log, auth and fault injection.
        admin = request.path.startswith("/__admin/")
        if not admin:
            body = await request.read() if request.can_read_body else b""
            auth = request.headers.get("Authorization")
            fake.requests.append(
                {
                    "method": request.method,
                    "path": request.path,
                    "query": dict(request.query),
                    "body": _parse_body(body),
                    "authorization": auth,
                }
            )
            public_paths = {
                "/System/Info/Public",
                "/Users/Public",
                "/Users/AuthenticateByName",
                "/QuickConnect/Initiate",
                "/QuickConnect/Connect",
                "/Users/AuthenticateWithQuickConnect",
            }
            if auth is not None:
                if request.path in public_paths:
                    if not _public_auth_ok(auth):
                        return web.json_response({"Error": "invalid Authorization header"}, status=401)
                elif not _valid_auth(auth):
                    return web.json_response({"Error": "invalid Authorization header"}, status=401)
            if fake.auth_enforced and request.path not in public_paths:
                token = _extract_token(request)
                if not token or token not in fake.valid_tokens:
                    return web.json_response({"twoFactorRequired": True}, status=403)
            status = None
            fault_target = request.path
            if request.query_string:
                fault_target = f"{request.path}?{request.query_string}"
            faults, release_generation = fake.faults.matching_snapshot(fault_target)
            for fault in faults:
                if fault.gate:
                    # Reuse this request's generation for every matched gate:
                    # clearing the original faults releases the whole request
                    # even if an unrelated gate is armed while it is parked.
                    await fake.faults.wait_for_generation(release_generation)
                if fault.delay_ms:
                    await asyncio.sleep(fault.delay_ms / 1000)
                if status is None and fault.status is not None:
                    status = fault.status
            if status is not None:
                return web.json_response(
                    {"Error": "injected fault", "Path": request.path}, status=status
                )
        return await handler(request)

    return middleware


def _parse_body(body: bytes):
    if not body:
        return None
    try:
        return json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return body.decode("utf-8", errors="replace")


async def _json_body(request: web.Request):
    try:
        return await request.json()
    except (json.JSONDecodeError, UnicodeDecodeError):
        return None


# --------------------------------------------------------------- endpoints


async def system_info(request: web.Request) -> web.Response:
    fake = _fake(request)
    # The full JF 12 /System/Info/Public field set (all values synthetic).
    return web.json_response({
        "Version": "12.4.0",
        "Id": fake.server_id,
        "ServerName": "jf-fake-server",
        "LocalAddress": "http://jf-fake.invalid",
        "ProductName": "Jellyfin Fake Server",
        "OperatingSystem": "Jellyfin Fake OS",
        "StartupWizardCompleted": True,
    })


async def user_items(request: web.Request) -> web.Response:
    return web.json_response(_fake(request).library.items_for(dict(request.query)))


async def user_views(request: web.Request) -> web.Response:
    return web.json_response(_fake(request).library.views())


async def user_items_latest(request: web.Request) -> web.Response:
    # JF 12: Latest returns a bare JSON array.
    return web.json_response(_fake(request).library.latest_items(dict(request.query)))


async def user_item_detail(request: web.Request) -> web.Response:
    item = _fake(request).library.item(request.match_info["id"])
    if item is None:
        return web.json_response({"Error": "item not found"}, status=404)
    return web.json_response(item)


async def user_items_resume(request: web.Request) -> web.Response:
    return web.json_response(_fake(request).library.resume_items(dict(request.query)))


async def shows_next_up(request: web.Request) -> web.Response:
    return web.json_response(_fake(request).library.next_up(dict(request.query)))


async def movie_recommendations(request: web.Request) -> web.Response:
    return web.json_response(
        _fake(request).library.movie_recommendations(dict(request.query))
    )


async def show_episodes(request: web.Request) -> web.Response:
    episodes = _fake(request).library.show_episodes(request.match_info["seriesId"], dict(request.query))
    return web.json_response(episodes)


async def media_segments(request: web.Request) -> web.Response:
    segments = _fake(request).library.media_segments(request.match_info["id"])
    return web.json_response({
        "Items": segments, "StartIndex": 0, "TotalRecordCount": len(segments),
    })


async def mark_played(request: web.Request) -> web.Response:
    try:
        item = _fake(request).library.mutate("set_played", id=request.match_info["id"], played=True)
    except ValueError:
        return web.json_response({"Error": "item not found"}, status=404)
    return web.json_response(item.get("UserData") or {})


async def mark_favorite(request: web.Request) -> web.Response:
    try:
        item = _fake(request).library.mutate("set_favorite", id=request.match_info["id"], favorite=True)
    except ValueError:
        return web.json_response({"Error": "item not found"}, status=404)
    return web.json_response(item.get("UserData") or {})


async def persons(request: web.Request) -> web.Response:
    return web.json_response(_fake(request).library.persons(dict(request.query)))


async def playback_info(request: web.Request) -> web.Response:
    fake = _fake(request)
    item_id = request.match_info["id"]
    item = fake.library.item(item_id)
    if item is None:
        return web.json_response({"Error": "item not found"}, status=404)
    body = await _json_body(request)
    body = body if isinstance(body, dict) else {}
    play_session_id = body.get("PlaySessionId") or fake.next_play_session_id(item_id)

    sources = [copy.deepcopy(s) for s in item.get("MediaSources") or []]
    sources.append(_transcode_source(item, sources, play_session_id))
    if fake.auth_enforced:
        token = _extract_token(request) or ""
        if token:
            from urllib.parse import quote
            q = f"ApiKey={quote(token, safe='')}"
            for src in sources:
                for key in ("DirectStreamUrl", "TranscodingUrl"):
                    url = src.get(key)
                    if isinstance(url, str) and url and "ApiKey=" not in url:
                        sep = "&" if "?" in url else "?"
                        src[key] = f"{url}{sep}{q}"
    return web.json_response({"MediaSources": sources, "PlaySessionId": play_session_id})


def _transcode_source(item: dict, direct_sources: list[dict], play_session_id: str) -> dict:
    """Synthesize a transcode-only source with higher resolution than any direct one.

    ``playback_rank``'s "direct beats higher-res transcode" rule is only a real
    test when the transcode source actually looks better on paper.
    """
    best_height = 0
    for source in direct_sources:
        for stream in source.get("MediaStreams") or []:
            if stream.get("Type") == "Video":
                best_height = max(best_height, int(stream.get("Height") or 0))
    height = best_height * 2 if best_height else 2160
    width = height * 16 // 9
    item_id = item["Id"]
    source_id = f"{item_id}-transcode"
    return {
        "Id": source_id,
        "Name": f"{height}p H264 AAC (Transcode)",
        "Path": item.get("Path"),
        "Container": "ts",
        "Size": None,
        "Bitrate": 4_000_000,
        "RunTimeTicks": item.get("RunTimeTicks"),
        "SupportsDirectPlay": False,
        "SupportsDirectStream": False,
        "SupportsTranscoding": True,
        "SupportsProbing": True,
        "DirectStreamUrl": None,
        "TranscodingUrl": (
            f"/Videos/{item_id}/master.m3u8?MediaSourceId={source_id}"
            f"&PlaySessionId={play_session_id}&VideoCodec=h264&AudioCodec=aac"
        ),
        "TranscodingSubProtocol": "hls",
        "MediaStreams": [
            {
                "Type": "Video",
                "Index": 0,
                "Codec": "h264",
                "CodecTag": "jf-h264-tag",
                "Width": width,
                "Height": height,
                "AspectRatio": "16:9",
                "VideoRangeType": "SDR",
                "VideoRange": "SDR",
                "Profile": "main",
                "BitRate": 4_000_000,
                "Score": 0,
                "Title": f"jf video 0",
                "DisplayTitle": f"{height}p H264",
                "Language": "eng",
                "IsDefault": False,
                "IsExternal": False,
                "IsForced": False,
                "IsHearingImpaired": False,
                "IsInterlaced": False,
                "IsOriginal": False,
                "IsTextSubtitleStream": False,
                "IsAVC": True,
                "IsAnamorphic": False,
                "SupportsExternalStream": False,
                "TimeBase": "1/1000000",
                "NalLengthSize": "4",
                "PixelFormat": "yuv420p",
                "Level": 40,
                "RefFrames": 4,
                "BitDepth": 8,
                "AverageFrameRate": 24,
                "RealFrameRate": 24,
                "ReferenceFrameRate": 24,
                "ColorPrimaries": "bt709",
                "ColorSpace": "bt709",
                "ColorTransfer": "bt709",
                "LocalizedDefault": "Default",
                "LocalizedExternal": "External",
                "LocalizedForced": "Forced",
                "LocalizedHearingImpaired": "Hearing Impaired",
                "LocalizedLanguage": "English",
                "LocalizedOriginal": "Original",
                "LocalizedUndefined": "Undefined",
            },
            {
                "Type": "Audio",
                "Index": 1,
                "Codec": "aac",
                "CodecTag": "jf-aac-tag",
                "Channels": 2,
                "ChannelLayout": "stereo",
                "SampleRate": 48_000,
                "AudioSpatialFormat": "None",
                "BitRate": 256_000,
                "Score": 0,
                "Title": "jf audio 1",
                "DisplayTitle": "2ch AAC",
                "Language": "eng",
                "Profile": "main",
                "IsDefault": True,
                "IsExternal": False,
                "IsForced": False,
                "IsHearingImpaired": False,
                "IsOriginal": False,
                "IsTextSubtitleStream": False,
                "SupportsExternalStream": False,
                "TimeBase": "1/1000000",
                "LocalizedDefault": "Default",
                "LocalizedExternal": "External",
                "LocalizedForced": "Forced",
                "LocalizedHearingImpaired": "Hearing Impaired",
                "LocalizedLanguage": "English",
                "LocalizedOriginal": "Original",
                "LocalizedUndefined": "Undefined",
            },
        ],
        "MediaAttachments": [],
        "Formats": [],
        "DefaultAudioStreamIndex": 1,
        "DefaultSubtitleStreamIndex": -1,
        "ETag": f"jf-etag-{source_id}",
        "Protocol": "Http",
        "Type": "Default",
        "VideoType": "VideoFile",
        "GenPtsInput": False,
        "HasSegments": False,
        "IgnoreDts": False,
        "IgnoreIndex": False,
        "IsInfiniteStream": False,
        "IsRemote": True,
        "ReadAtNativeFramerate": False,
        "RequiresClosing": False,
        "RequiresLooping": False,
        "RequiresOpening": False,
        "UseMostCompatibleTranscodingProfile": False,
    }


async def session_playing(request: web.Request) -> web.Response:
    fake = _fake(request)
    body = await _json_body(request)
    fake.session_reports.append({"path": request.path, "body": body})
    if isinstance(body, dict) and body.get("PlayMethod") == "Transcode":
        play_session_id = body.get("PlaySessionId")
        if play_session_id:
            fake.active_encodings[play_session_id] = {
                "item_id": body.get("ItemId"),
                "device_id": _extract_device_id(request),
            }
    return web.Response(status=204)


async def stop_active_encoding(request: web.Request) -> web.Response:
    fake = _fake(request)
    play_session_id = request.query.get("playSessionId", "")
    device_id = request.query.get("deviceId", "")
    if not play_session_id or not device_id:
        return web.json_response({"Error": "missing deviceId or playSessionId"}, status=400)
    if play_session_id not in fake.active_encodings:
        return web.json_response({"Error": "active encoding not found"}, status=404)
    fake.active_encodings.pop(play_session_id)
    return web.Response(status=204)


async def session_progress(request: web.Request) -> web.Response:
    fake = _fake(request)
    fake.session_reports.append({"path": request.path, "body": await _json_body(request)})
    return web.Response(status=204)


async def session_stopped(request: web.Request) -> web.Response:
    fake = _fake(request)
    body = (await _json_body(request)) or {}
    fake.session_reports.append({"path": request.path, "body": body})
    item_id = body.get("ItemId")
    item = fake.library.item(item_id) if item_id else None
    if item is not None:
        position = int(body.get("PositionTicks") or 0)
        runtime = int(body.get("RunTimeTicks") or item.get("RunTimeTicks") or 0)
        # Mirror real server semantics: >= 90% watched counts as played.
        if runtime > 0 and position / runtime >= 0.9:
            fake.library.mutate("set_played", id=item_id, played=True)
    return web.Response(status=204)


async def kodisync_get_items(request: web.Request) -> web.Response:
    fake = _fake(request)
    last_update = request.query.get("LastUpdateDT", request.query.get("lastUpdateDT", ""))
    return web.json_response(fake.library.kodisync_items(last_update))


async def item_image(request: web.Request) -> web.Response:
    return web.Response(body=_PNG_1X1, content_type="image/png")


async def video_stream(request: web.Request) -> web.Response:
    return web.Response(body=b"jf-video", content_type="application/octet-stream")


async def subtitle_stream(request: web.Request) -> web.Response:
    codec = (request.match_info.get("codec") or "").lower()
    if codec == "srt":
        return web.Response(body=_SRT_TINY, content_type="application/x-subtitle")
    if codec == "vtt":
        return web.Response(body=_VTT_TINY, content_type="text/vtt")
    return web.Response(body=b"\x00jf", content_type="application/octet-stream")


async def authenticate_by_name(request: web.Request) -> web.Response:
    fake = _fake(request)
    body = (await _json_body(request)) or {}
    username = body.get("Username")
    pw = body.get("Pw")
    if (
        not fake.auth_username
        or username != fake.auth_username
        or pw != fake.auth_app_password
    ):
        return web.json_response({"Error": "Invalid username or password"}, status=401)
    token = fake.mint_token()
    return web.json_response(
        {
            "User": {"Id": fake.auth_user_id, "Name": fake.auth_username},
            "AccessToken": token,
            "ServerId": fake.server_id,
            "SessionInfo": {},
        }
    )


async def public_users(request: web.Request) -> web.Response:
    fake = _fake(request)
    return web.json_response(
        [
            {
                "Id": fake.auth_user_id,
                "Name": fake.auth_username or "e2e-user",
                "HasPassword": bool(fake.auth_app_password),
            }
        ]
    )


def _quick_connect_payload(state: dict) -> dict:
    return {
        "Code": state["Code"],
        "Secret": state["Secret"],
        "Authenticated": bool(state["Authenticated"]),
        "DeviceId": state.get("DeviceId", ""),
        "DeviceName": state.get("DeviceName", ""),
        "AppName": "jellykodi-rs",
        "AppVersion": "e2e",
    }


async def quick_connect_initiate(request: web.Request) -> web.Response:
    fake = _fake(request)
    fake._quick_connect_counter += 1
    code = f"{fake._quick_connect_counter:06d}"
    secret = f"e2e-qc-secret-{fake._quick_connect_counter}"
    state = {
        "Code": code,
        "Secret": secret,
        "Authenticated": False,
        "Polls": 0,
        "DeviceId": _extract_device_id(request),
        "DeviceName": "",
    }
    fake.quick_connect[secret] = state
    return web.json_response(_quick_connect_payload(state))


async def quick_connect_connect(request: web.Request) -> web.Response:
    fake = _fake(request)
    secret = request.query.get("secret", "")
    state = fake.quick_connect.get(secret)
    if state is None:
        return web.json_response({"Error": "unknown Quick Connect secret"}, status=404)
    state["Polls"] += 1
    if fake.quick_connect_auto_authorize:
        state["Authenticated"] = True
    return web.json_response(_quick_connect_payload(state))


async def authenticate_with_quick_connect(request: web.Request) -> web.Response:
    fake = _fake(request)
    body = (await _json_body(request)) or {}
    secret = body.get("Secret") or body.get("secret") or ""
    state = fake.quick_connect.get(secret)
    if state is None or not state.get("Authenticated"):
        return web.json_response({"Error": "Quick Connect is not authorized"}, status=401)
    token = fake.mint_token()
    user_name = fake.auth_username or "e2e-user"
    return web.json_response(
        {
            "User": {"Id": fake.auth_user_id, "Name": user_name},
            "AccessToken": token,
            "ServerId": fake.server_id,
            "SessionInfo": {},
        }
    )


async def websocket_handler(request: web.Request) -> web.WebSocketResponse:
    fake = _fake(request)
    # JF 12: capital-A ApiKey= only.
    api_key = request.query.get("ApiKey", "")
    if fake.auth_enforced and api_key not in fake.valid_tokens:
        return web.json_response({"twoFactorRequired": True}, status=403)
    if not api_key:
        return web.Response(status=400, text="missing ApiKey")
    ws = web.WebSocketResponse(autoping=True)
    await ws.prepare(request)
    fake._websockets.add(ws)
    # Track the transport for FakeJellyfin.close_ws_clients (POST /__admin/ws/close).
    fake._ws_transports[ws] = request.transport
    try:
        await ws.send_json({"MessageType": "ForceKeepAlive"})
        async for msg in ws:
            if msg.type == WSMsgType.TEXT:
                try:
                    data = json.loads(msg.data)
                except json.JSONDecodeError:
                    continue
                fake.ws_messages.append(data)
                if isinstance(data, dict) and data.get("MessageType") in ("KeepAlive", "ForceKeepAlive"):
                    await ws.send_json({"MessageType": "KeepAlive"})
            elif msg.type in (WSMsgType.ERROR, WSMsgType.CLOSE):
                break
    finally:
        fake._websockets.discard(ws)
        fake._ws_transports.pop(ws, None)
    return ws


def _routes() -> list:
    return [
        web.get("/System/Info/Public", system_info),
        web.get("/System/Info", system_info),
        web.get("/Users/Public", public_users),
        web.post("/Users/AuthenticateByName", authenticate_by_name),
        web.post("/QuickConnect/Initiate", quick_connect_initiate),
        web.get("/QuickConnect/Connect", quick_connect_connect),
        web.post("/Users/AuthenticateWithQuickConnect", authenticate_with_quick_connect),
        web.get("/Users/{uid}/Items", user_items),
        web.get("/Users/{uid}/Views", user_views),
        # Latest must be registered before the {id} route.
        web.get("/Users/{uid}/Items/Latest", user_items_latest),
        web.get("/Users/{uid}/Items/{id}", user_item_detail),
        web.get("/UserItems/Resume", user_items_resume),
        web.get("/Shows/NextUp", shows_next_up),
        web.get("/Movies/Recommendations", movie_recommendations),
        web.get("/Shows/{seriesId}/Episodes", show_episodes),
        web.get("/MediaSegments/{id}", media_segments),
        web.post("/Users/{uid}/PlayedItems/{id}", mark_played),
        web.post("/Users/{uid}/FavoriteItems/{id}", mark_favorite),
        web.get("/Persons", persons),
        web.post("/Items/{id}/PlaybackInfo", playback_info),
        web.post("/Sessions/Playing", session_playing),
        web.post("/Sessions/Playing/Progress", session_progress),
        web.post("/Sessions/Playing/Stopped", session_stopped),
        web.delete("/Videos/ActiveEncodings", stop_active_encoding),
        web.get("/Jellyfin.Plugin.KodiSyncQueue/{uid}/GetItems", kodisync_get_items),
        web.get("/Jellyfin.Plugin.KodiSyncQueue/{uid}/getItems", kodisync_get_items),
        web.get("/Items/{id}/Images/{type}", item_image),
        web.get("/Videos/{id}/stream", video_stream),
        web.get("/Videos/{id}/{source}/Subtitles/{index}/Stream.{codec}", subtitle_stream),
        web.get("/socket", websocket_handler),
    ]
