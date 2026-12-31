from __future__ import annotations

import json
import os
import queue
import subprocess
import sys
import threading
from urllib.parse import urlparse

import xbmc
import xbmcaddon
import xbmcgui

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import addon_config


class WizardError(Exception):
    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code
        self.message = message


class WizardCancelled(Exception):
    pass


def _log(message: str, level=None) -> None:
    try:
        xbmc.log(
            f"[jellykodi] setup: {message}",
            xbmc.LOGINFO if level is None else level,
        )
    except Exception:
        pass


def _normalize_url(url: str) -> str:
    url = (url or "").strip().rstrip("/")
    if url and not url.lower().startswith(("http://", "https://")):
        url = "http://" + url
    return url


def _normalize_user_id(value: str) -> str:
    return (value or "").replace("-", "").replace("{", "").replace("}", "").lower()


def _url_origin(url: str) -> tuple[str, str, int] | None:
    raw = url or ""
    if "\\" in raw or any(ch.isspace() or ord(ch) < 0x20 for ch in raw):
        return None
    try:
        parsed = urlparse(raw)
        hostname = parsed.hostname
        port = parsed.port
    except ValueError:
        return None
    if "@" in parsed.netloc or parsed.username is not None or parsed.password is not None:
        return None
    if parsed.scheme not in ("http", "https") or not hostname:
        return None
    if "\\" in hostname or any(ch.isspace() for ch in hostname):
        return None
    if port is None:
        port = 443 if parsed.scheme == "https" else 80
    return (parsed.scheme, hostname.lower(), port)


def _same_origin(existing_url: str, new_url: str) -> bool:
    existing = _url_origin(existing_url)
    return existing is not None and existing == _url_origin(new_url)


def _helper(args: list[str], input_data: str | None = None, timeout: float = 30.0) -> object:
    cmd = [addon_config.binary_path(), "setup", *args]
    try:
        proc = subprocess.run(
            cmd,
            input=input_data,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
    except FileNotFoundError as exc:
        raise WizardError("binary_missing", f"jellykodi-rs binary not found: {exc}") from exc
    except subprocess.TimeoutExpired as exc:
        raise WizardError("timeout", "The setup helper timed out.") from exc
    lines = [line for line in (proc.stdout or "").splitlines() if line.strip()]
    if not lines:
        detail = (proc.stderr or "").strip()
        raise WizardError(
            "helper_failed",
            detail if detail else f"Setup helper exited with code {proc.returncode}",
        )
    try:
        payload = json.loads(lines[-1])
    except json.JSONDecodeError as exc:
        raise WizardError("helper_failed", "Setup helper returned invalid output.") from exc
    if isinstance(payload, dict) and payload.get("event") == "error":
        raise WizardError(
            str(payload.get("code") or "helper_failed"),
            str(payload.get("message") or "Setup helper failed."),
        )
    if proc.returncode != 0:
        if isinstance(payload, dict) and payload.get("message"):
            raise WizardError(
                str(payload.get("code") or "helper_failed"),
                str(payload.get("message")),
            )
        raise WizardError("helper_failed", f"Setup helper exited with code {proc.returncode}")
    return payload


def _show_error(message: str, heading: str = "JellyKodi setup") -> None:
    try:
        xbmcgui.Dialog().ok(heading, message)
    except Exception:
        try:
            xbmcgui.Dialog().notification(
                "JellyKodi", message, xbmcgui.NOTIFICATION_ERROR, 5000
            )
        except Exception:
            pass


def _ask_text(heading: str, default: str = "", hidden: bool = False) -> str | None:
    keyboard = xbmc.Keyboard(default or "", heading)
    if hasattr(keyboard, "setHeading"):
        keyboard.setHeading(heading)
    if hasattr(keyboard, "setDefault"):
        keyboard.setDefault(default or "")
    if hidden and hasattr(keyboard, "setHiddenInput"):
        keyboard.setHiddenInput(True)
    keyboard.doModal()
    if not keyboard.isConfirmed():
        return None
    return keyboard.getText()


def _yesno(heading: str, message: str) -> bool:
    try:
        return bool(xbmcgui.Dialog().yesno(heading, message))
    except Exception:
        return False


def _select(heading: str, options: list[str]) -> int:
    try:
        return int(xbmcgui.Dialog().select(heading, options))
    except Exception:
        return -1


def _device_flags() -> list[str]:
    addon = xbmcaddon.Addon()
    device_id = addon.getSetting("device_id") or "jellykodi-coreelec"
    return ["--device-id", device_id, "--device-name", "CoreELEC"]


def _discover() -> list[dict]:
    progress = xbmcgui.DialogProgress()
    try:
        progress.create("JellyKodi setup", "Searching for Jellyfin servers...")
    except Exception:
        progress = None
    try:
        result = _helper(["discover", "--timeout-secs", "4"], timeout=12.0)
    except WizardError as exc:
        _log(f"discovery failed: {exc.message}")
        result = []
    finally:
        if progress is not None:
            try:
                progress.close()
            except Exception:
                pass
    if not isinstance(result, list):
        return []
    return [item for item in result if isinstance(item, dict) and item.get("address")]


def _choose_server(existing_url: str) -> str | None:
    servers = _discover()
    labels = []
    for server in servers:
        name = server.get("name") or "Jellyfin"
        address = server.get("address") or ""
        labels.append(f"{name} ({address})")
    manual_index = len(labels)
    labels.append("Enter server address manually")
    cancel_index = len(labels)
    labels.append("Cancel")
    choice = _select("Select Jellyfin server", labels)
    if choice < 0 or choice == cancel_index:
        return None
    if choice == manual_index:
        entered = _ask_text(
            "Jellyfin server URL",
            existing_url or "http://",
        )
        if entered is None:
            return None
        url = _normalize_url(entered)
        if not url:
            return None
        return url
    return _normalize_url(str(servers[choice].get("address") or ""))


def _probe_flow(existing_url: str) -> tuple[str, dict, bool, bool] | None:
    url = _choose_server(existing_url)
    while url:
        try:
            info = _helper(["probe", "--url", url])
        except WizardError as exc:
            if not _yesno(
                "Server unreachable",
                f"{exc.message}\n\nTry another server address?",
            ):
                return None
            url = _choose_server(existing_url)
            continue
        if not isinstance(info, dict):
            _show_error("Server probe returned invalid data.")
            return None
        server = info.get("server") or {}
        if not isinstance(server, dict) or not server.get("id"):
            _show_error("This server did not identify itself as Jellyfin.")
            return None
        transport = info.get("transport")
        if transport == "public_http":
            _show_error(
                "Refusing to sign in over public plain HTTP. Use an HTTPS address."
            )
            if not _yesno("Change server", "Select another server address?"):
                return None
            url = _choose_server(existing_url)
            continue
        allow_private_http = False
        if info.get("requires_insecure_confirmation"):
            if not _yesno(
                "Unencrypted connection",
                "This server uses plain HTTP on the local network. "
                "Your sign-in and token will be sent unencrypted, and the "
                "password will not be saved for automatic re-authentication.\n\n"
                "Continue?",
            ):
                return None
            allow_private_http = True
        return (
            url,
            server,
            bool(info.get("password_storable")),
            allow_private_http,
        )
    return None


def _map_db_path(existing_cfg: dict) -> str:
    return existing_cfg.get("map_db_path") or os.path.join(
        addon_config.profile_dir(), "jellykodi_map.db"
    )


def _library_status(existing_cfg: dict) -> dict:
    map_db = _map_db_path(existing_cfg)
    status = _helper(["library", "--map-db", map_db])
    if not isinstance(status, dict):
        raise WizardError(
            "library_read_failed",
            "Could not inspect the existing library. Setup stopped before saving any changes.",
        )
    return status


def _progress_canceled(progress) -> bool:
    if progress is None:
        return False
    try:
        for name in ("iscanceled", "isCanceled"):
            checker = getattr(progress, name, None)
            if checker is not None:
                return bool(checker())
    except Exception:
        return False
    return False


def _keep_account_available(
    existing_cfg: dict,
    server: dict,
    library: dict,
    url: str,
    password_storable: bool,
) -> bool:
    existing_server_id = existing_cfg.get("server_id") or library.get("server_id")
    if not existing_server_id or existing_server_id != server.get("id"):
        return False
    # A self-reported public server ID is not proof that a different origin owns
    # the existing credentials; only keep the account on the already-trusted origin.
    if not _same_origin(existing_cfg.get("server_url") or "", url):
        return False
    user_id = existing_cfg.get("user_id") or ""
    if not user_id:
        return False
    cached = addon_config.resolve_keep_token(
        existing_cfg,
        existing_cfg.get("server_url") or url,
        str(server.get("id") or ""),
        user_id,
    )
    has_stored_token = bool(existing_cfg.get("access_token") or cached)
    if not password_storable:
        # The selected transport cannot retain credentials, so an address-only
        # edit is only safe when an eligible token already exists.
        return has_stored_token
    return has_stored_token or bool(
        existing_cfg.get("username") and existing_cfg.get("app_password")
    )


def _quick_connect(
    url: str,
    allow_private_http: bool,
) -> dict | None:
    args = [
        "quick-connect",
        "--url",
        url,
        *_device_flags(),
        "--timeout-secs",
        "60",
    ]
    if allow_private_http:
        args.append("--allow-private-http")
    cmd = [addon_config.binary_path(), "setup", *args]
    try:
        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )
    except OSError as exc:
        raise WizardError("binary_missing", f"Could not start setup helper: {exc}") from exc

    events: queue.Queue = queue.Queue()

    def _reader() -> None:
        try:
            assert proc.stdout is not None
            for line in proc.stdout:
                events.put(line)
        finally:
            events.put(None)

    reader_thread = threading.Thread(target=_reader, daemon=True)
    reader_thread.start()
    progress = xbmcgui.DialogProgress()
    try:
        progress.create("JellyKodi Quick Connect", "Starting Quick Connect...")
    except Exception:
        progress = None

    done = None
    error = None
    code = None
    cancelled = False
    try:
        while True:
            if _progress_canceled(progress):
                cancelled = True
                break
            try:
                line = events.get(timeout=0.2)
            except queue.Empty:
                if proc.poll() is not None:
                    reader_thread.join(timeout=0.5)
                    try:
                        line = events.get_nowait()
                    except queue.Empty:
                        if done is None and error is None:
                            error = WizardError(
                                "helper_failed",
                                "Quick Connect helper ended unexpectedly.",
                            )
                        break
                else:
                    continue
            if line is None:
                if done is None and error is None:
                    error = WizardError(
                        "helper_failed",
                        "Quick Connect helper ended before completing.",
                    )
                break
            try:
                payload = json.loads(line)
            except json.JSONDecodeError:
                continue
            if not isinstance(payload, dict):
                continue
            event = payload.get("event")
            if event == "prompt":
                code = str(payload.get("code") or "")
                if progress is not None:
                    try:
                        progress.update(
                            0,
                            f"Code: {code}\n\n"
                            "Open Settings → Quick Connect in a signed-in "
                            "Jellyfin client (such as Jellyfin Web) and enter this code\n"
                            f"{url}",
                        )
                    except Exception:
                        pass
            elif event == "done":
                done = payload
                break
            elif event == "error":
                error = WizardError(
                    str(payload.get("code") or "quick_connect_failed"),
                    str(payload.get("message") or "Quick Connect failed."),
                )
                break
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=2)
        if progress is not None:
            try:
                progress.close()
            except Exception:
                pass
    if cancelled:
        return None
    if error is not None:
        raise error
    if done is None:
        raise WizardError("quick_connect_failed", "Quick Connect did not complete.")
    done.pop("event", None)
    _log(f"quick connect completed with code={code}")
    return done


def _public_users(url: str) -> list[dict]:
    try:
        users = _helper(["users", "--url", url])
    except WizardError:
        return []
    if not isinstance(users, list):
        return []
    return [user for user in users if isinstance(user, dict) and user.get("id")]


def _password_login(
    url: str,
    allow_private_http: bool,
    existing_cfg: dict,
) -> tuple[dict, str, str] | None:
    users = _public_users(url)
    username = None
    if users:
        labels = [str(user.get("name") or "User") for user in users]
        manual_index = len(labels)
        labels.append("Enter username manually")
        cancel_index = len(labels)
        labels.append("Cancel")
        choice = _select("Jellyfin user", labels)
        if choice < 0 or choice == cancel_index:
            return None
        if choice == manual_index:
            username = _ask_text(
                "Jellyfin username",
                existing_cfg.get("username") or "",
            )
        else:
            username = str(users[choice].get("name") or "")
    else:
        username = _ask_text(
            "Jellyfin username",
            existing_cfg.get("username") or "",
        )
    if username is None or not username.strip():
        return None
    username = username.strip()
    password = _ask_text("Jellyfin password", "", hidden=True)
    if password is None:
        return None
    args = [
        "login",
        "--url",
        url,
        *_device_flags(),
    ]
    if allow_private_http:
        args.append("--allow-private-http")
    result = _helper(
        args,
        input_data=json.dumps({"username": username, "password": password}),
        timeout=40.0,
    )
    if not isinstance(result, dict):
        raise WizardError("login_failed", "Sign-in returned invalid data.")
    return result, username, password


def _confirmation_library(library: dict, existing_cfg: dict) -> dict:
    empty = not library.get("present") or int(library.get("count") or 0) <= 0
    if empty and addon_config.config_complete(existing_cfg):
        return {
            "present": True,
            "count": 1,
            "server_id": existing_cfg.get("server_id"),
            "user_id": existing_cfg.get("user_id"),
        }
    return library


def _needs_rebuild_confirmation(
    server_id: str,
    user_id: str,
    library: dict,
) -> bool:
    if not library.get("present") or int(library.get("count") or 0) <= 0:
        return False
    stored_server = library.get("server_id")
    stored_user = library.get("user_id")
    if not stored_server or not stored_user:
        return True
    return (
        stored_server != server_id
        or _normalize_user_id(stored_user) != _normalize_user_id(user_id)
    )


def _choose_auth(
    url: str,
    server: dict,
    password_storable: bool,
    allow_private_http: bool,
    existing_cfg: dict,
    library: dict,
) -> dict | None:
    keep_available = _keep_account_available(
        existing_cfg, server, library, url, password_storable
    )
    options = []
    if keep_available:
        options.append("Update server address only (keep account)")
    options.append("Quick Connect")
    options.append("Username and password")
    options.append("Cancel")
    choice = _select("Sign in to Jellyfin", options)
    if choice < 0:
        return None
    selected = options[choice]
    if selected == "Cancel":
        return None
    if selected.startswith("Update server address"):
        user_id = existing_cfg.get("user_id") or ""
        token = addon_config.resolve_keep_token(
            existing_cfg,
            existing_cfg.get("server_url") or url,
            str(server.get("id") or existing_cfg.get("server_id") or ""),
            user_id,
        ) or existing_cfg.get("access_token") or ""
        result = {
            "access_token": token,
            "user_id": user_id,
            "user_name": "",
            "server_id": server.get("id") or "",
            "server_name": server.get("server_name") or "",
            "store_password": password_storable,
        }
        return {
            "kind": "keep",
            "result": result,
            "username": existing_cfg.get("username") or "",
            "password": existing_cfg.get("app_password") or "",
            "store_password": password_storable,
        }
    while True:
        try:
            if selected == "Quick Connect":
                result = _quick_connect(url, allow_private_http)
                if result is None:
                    return None
                return {
                    "kind": "quick_connect",
                    "result": result,
                    "username": "",
                    "password": "",
                    "store_password": False,
                }
            password_result = _password_login(url, allow_private_http, existing_cfg)
            if password_result is None:
                return None
            result, username, password = password_result
            store_password = bool(result.get("store_password")) and password_storable
            return {
                "kind": "password",
                "result": result,
                "username": username,
                "password": password,
                "store_password": store_password,
            }
        except WizardError as exc:
            if not _yesno(
                "Sign-in failed",
                f"{exc.message}\n\nTry signing in again?",
            ):
                return None


def run_wizard() -> bool:
    try:
        addon = xbmcaddon.Addon()
        try:
            existing_cfg = addon_config.load_config()
        except addon_config.ConfigError as exc:
            raise WizardError("config_invalid", str(exc))
        existing_url = existing_cfg.get("server_url") or ""
        probed = _probe_flow(existing_url)
        if probed is None:
            return False
        url, server, password_storable, allow_private_http = probed
        library = _library_status(existing_cfg)
        selected = _choose_auth(
            url,
            server,
            password_storable,
            allow_private_http,
            existing_cfg,
            library,
        )
        if selected is None:
            return False
        result = selected["result"]
        probe_server_id = str(server.get("id") or "")
        result_server_id = str(result.get("server_id") or "")
        if probe_server_id and result_server_id and probe_server_id != result_server_id:
            raise WizardError(
                "server_changed",
                "The server reported a different identity during sign-in. "
                "Run the setup wizard again.",
            )
        server_id = probe_server_id or result_server_id
        user_id = str(result.get("user_id") or existing_cfg.get("user_id") or "")
        # Refresh the library snapshot after the sign-in dialogs so a library
        # populated while they were open still requires rebuild confirmation.
        library = _library_status(existing_cfg)
        needs_rebuild = _needs_rebuild_confirmation(
            server_id, user_id, _confirmation_library(library, existing_cfg)
        )
        if needs_rebuild and not _yesno(
            "Existing library belongs to another server or user",
            "The current Kodi library and map are left in place until a "
            "full resync from the new server succeeds. The existing "
            "database backup is kept.\n\nContinue?",
        ):
            return False
        addon_config.save_setup_result(
            url,
            server_id,
            result,
            keep_account=selected["kind"] == "keep",
            store_password=bool(selected["store_password"]),
            username=selected["username"],
            password=selected["password"],
            rebuild_library=needs_rebuild,
            restart=False,
            expected_server_url=str(existing_cfg.get("server_url") or ""),
            expected_user_id=str(existing_cfg.get("user_id") or ""),
            expected_server_id=str(existing_cfg.get("server_id") or ""),
            addon=addon,
        )
        addon_config.request_restart(addon)
        try:
            xbmcgui.Dialog().notification(
                "JellyKodi",
                "Setup complete",
                xbmcgui.NOTIFICATION_INFO,
                3000,
            )
        except Exception:
            pass
        _log(f"setup saved server={url} server_id={server_id}")
        return True
    except WizardCancelled:
        return False
    except WizardError as exc:
        _log(f"setup failed code={exc.code}: {exc.message}", getattr(xbmc, "LOGERROR", None))
        _show_error(exc.message)
        return False
    except ValueError as exc:
        _log(f"setup rejected: {exc}", getattr(xbmc, "LOGERROR", None))
        _show_error(str(exc))
        return False
    except Exception as exc:
        _log(f"setup crashed: {exc}", getattr(xbmc, "LOGERROR", None))
        _show_error(str(exc))
        return False
