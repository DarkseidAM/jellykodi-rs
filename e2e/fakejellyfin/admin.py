"""Admin control plane for the fake Jellyfin server (``/__admin/*``).

Never hit by the sidecar; the e2e harness uses it to drive the fake:
``reset``, ``mutate``, ``ws``, ``ws/close``, ``fault``, ``faults/clear``,
``requests``, ``state``.  The plane needs no auth, is exempt from fault injection (so the
harness can always recover), and is not recorded in ``FakeJellyfin.requests``
(that log is sidecar traffic only).
"""

from __future__ import annotations

import json

from aiohttp import web

#: Shared application key for the ``FakeJellyfin`` handle.
FAKE_KEY: web.AppKey = web.AppKey("fake", object)


def setup_admin(app: web.Application, fake) -> None:
    app[FAKE_KEY] = fake
    app.router.add_post("/__admin/reset", _reset)
    app.router.add_post("/__admin/mutate", _mutate)
    app.router.add_post("/__admin/ws", _ws)
    app.router.add_post("/__admin/ws/close", _ws_close)
    app.router.add_post("/__admin/fault", _fault)
    app.router.add_post("/__admin/faults/clear", _faults_clear)
    app.router.add_post("/__admin/auth", _auth)
    app.router.add_post("/__admin/quickconnect", _quickconnect)
    app.router.add_get("/__admin/requests", _requests)
    app.router.add_get("/__admin/state", _state)


def _fake(request: web.Request):
    return request.app[FAKE_KEY]


async def _reset(request: web.Request) -> web.Response:
    _fake(request).reset()
    return web.json_response({"ok": True})


async def _mutate(request: web.Request) -> web.Response:
    fake = _fake(request)
    try:
        body = await _json_body(request)
        op = body.pop("op", None)
        if not op:
            raise ValueError("body must include an 'op' field")
        item = fake.library.mutate(op, **body)
    except (ValueError, TypeError, json.JSONDecodeError) as exc:
        return web.json_response({"ok": False, "error": str(exc)}, status=400)
    return web.json_response({"ok": True, "item": item})


async def _ws(request: web.Request) -> web.Response:
    fake = _fake(request)
    try:
        message = await _json_body(request)
    except ValueError as exc:
        return web.json_response({"ok": False, "error": str(exc)}, status=400)
    fake.push_ws(message)
    return web.json_response({"ok": True, "clients": fake.ws_client_count})


async def _ws_close(request: web.Request) -> web.Response:
    """Force-close every client socket (Task 9 reconnect coverage)."""
    fake = _fake(request)
    closed = await fake.close_ws_clients()
    return web.json_response({"ok": True, "closed": closed})


async def _fault(request: web.Request) -> web.Response:
    fake = _fake(request)
    try:
        body = await _json_body(request)
        fault = fake.set_fault(
            body.get("path_needle", ""),
            status=body.get("status"),
            delay_ms=body.get("delay_ms"),
            gate=bool(body.get("gate", False)),
        )
    except (ValueError, TypeError, json.JSONDecodeError) as exc:
        return web.json_response({"ok": False, "error": str(exc)}, status=400)
    return web.json_response({"ok": True, "fault": fault.as_dict()})


async def _faults_clear(request: web.Request) -> web.Response:
    _fake(request).clear_faults()
    return web.json_response({"ok": True, "faults": []})


async def _auth(request: web.Request) -> web.Response:
    fake = _fake(request)
    try:
        body = await _json_body(request)
    except (ValueError, json.JSONDecodeError) as exc:
        return web.json_response({"ok": False, "error": str(exc)}, status=400)
    if body.get("clear"):
        fake.auth_enforced = False
        fake.auth_username = ""
        fake.auth_app_password = ""
        fake.auth_user_id = "u1"
        fake.valid_tokens.clear()
        fake._token_counter = 0
    else:
        if "enforced" in body:
            fake.auth_enforced = bool(body["enforced"])
        if "username" in body:
            fake.auth_username = str(body["username"])
        if "app_password" in body:
            fake.auth_app_password = str(body["app_password"])
        if "user_id" in body:
            fake.auth_user_id = str(body["user_id"])
        if "server_id" in body:
            fake.server_id = str(body["server_id"])
        if "valid_tokens" in body:
            fake.valid_tokens = {str(t) for t in body["valid_tokens"]}
        if body.get("revoke"):
            fake.valid_tokens.clear()
    return web.json_response({"ok": True, "auth": fake.auth_state()})


async def _quickconnect(request: web.Request) -> web.Response:
    fake = _fake(request)
    try:
        body = await _json_body(request)
    except (ValueError, json.JSONDecodeError) as exc:
        return web.json_response({"ok": False, "error": str(exc)}, status=400)
    if body.get("clear"):
        fake.quick_connect.clear()
        fake.quick_connect_auto_authorize = False
    if "auto_authorize" in body:
        fake.quick_connect_auto_authorize = bool(body["auto_authorize"])
    if body.get("authenticated"):
        secret = body.get("secret")
        if secret:
            state = fake.quick_connect.get(str(secret))
            if state is not None:
                state["Authenticated"] = True
        else:
            for state in fake.quick_connect.values():
                state["Authenticated"] = True
    return web.json_response(
        {
            "ok": True,
            "auto_authorize": fake.quick_connect_auto_authorize,
            "sessions": [
                {
                    "code": state["Code"],
                    "authenticated": bool(state["Authenticated"]),
                    "polls": state.get("Polls", 0),
                }
                for state in fake.quick_connect.values()
            ],
        }
    )


async def _requests(request: web.Request) -> web.Response:
    return web.json_response({"requests": _fake(request).requests})


async def _state(request: web.Request) -> web.Response:
    fake = _fake(request)
    return web.json_response(
        {
            "library": fake.library.state(),
            "faults": fake.faults.snapshot(),
            "requests": len(fake.requests),
            "ws_clients": fake.ws_client_count,
            "auth": fake.auth_state(),
        }
    )


async def _json_body(request: web.Request) -> dict:
    body = await request.json()
    if not isinstance(body, dict):
        raise ValueError("body must be a JSON object")
    return body
