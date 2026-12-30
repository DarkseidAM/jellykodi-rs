from __future__ import annotations

import json
import os
from urllib.parse import urlparse

import xbmcaddon
import xbmcvfs

DEFAULT_SERVER_URL = "https://jellyfin.example.com"

CONFIG_DEFAULTS = {
    "device_name": "CoreELEC",
    "playback_timeout_secs": 20,
    "http_timeout_secs": 60,
    "sync_page_size": 300,
    "sync_concurrency": 4,
    "sync_concurrency_playing": 1,
    "cast_limit": 15,
    "kodisync_poll_secs": 300,
}


def _addon(addon=None):
    return addon if addon is not None else xbmcaddon.Addon()


def profile_dir(addon=None) -> str:
    return xbmcvfs.translatePath(_addon(addon).getAddonInfo("profile"))


def config_path(addon=None) -> str:
    return os.path.join(profile_dir(addon), "config.json")


def sock_path(addon=None) -> str:
    return os.path.join(profile_dir(addon), "jellykodi.sock")


def binary_path(addon=None) -> str:
    base = xbmcvfs.translatePath(_addon(addon).getAddonInfo("path"))
    return os.path.join(base, "bin", "jellykodi-rs")


def daemon_log_path(addon=None) -> str:
    return os.path.join(profile_dir(addon), "daemon.log")


def load_config(path: str | None = None, addon=None) -> dict:
    path = path or config_path(addon)
    if not os.path.exists(path):
        return {}
    try:
        with open(path, encoding="utf-8") as fh:
            loaded = json.load(fh)
    except Exception:
        return {}
    return loaded if isinstance(loaded, dict) else {}


def write_config(cfg: dict, path: str | None = None, addon=None) -> None:
    path = path or config_path(addon)
    directory = os.path.dirname(path)
    os.makedirs(directory, exist_ok=True)
    tmp = os.path.join(directory, f".config.json.tmp.{os.getpid()}")
    try:
        os.unlink(tmp)
    except FileNotFoundError:
        pass
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            json.dump(cfg, fh, indent=2)
        os.chmod(tmp, 0o600)
        os.replace(tmp, path)
    except Exception:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def _infra_defaults(addon=None) -> dict:
    profile = profile_dir(addon)
    return {
        "device_name": CONFIG_DEFAULTS["device_name"],
        "socket_path": sock_path(addon),
        "kodi_db_dir": xbmcvfs.translatePath("special://database"),
        "staging_dir": xbmcvfs.translatePath("special://temp"),
        "map_db_path": os.path.join(profile, "jellykodi_map.db"),
        "playback_timeout_secs": CONFIG_DEFAULTS["playback_timeout_secs"],
        "http_timeout_secs": CONFIG_DEFAULTS["http_timeout_secs"],
        "sync_page_size": CONFIG_DEFAULTS["sync_page_size"],
        "sync_concurrency": CONFIG_DEFAULTS["sync_concurrency"],
        "sync_concurrency_playing": CONFIG_DEFAULTS["sync_concurrency_playing"],
        "cast_limit": CONFIG_DEFAULTS["cast_limit"],
        "kodisync_poll_secs": CONFIG_DEFAULTS["kodisync_poll_secs"],
    }


def config_complete(cfg: dict | None) -> bool:
    if not isinstance(cfg, dict):
        return False
    server_url = (cfg.get("server_url") or "").rstrip("/")
    if not server_url or server_url == DEFAULT_SERVER_URL:
        return False
    parsed = urlparse(server_url)
    if parsed.scheme not in ("http", "https") or not parsed.netloc:
        return False
    if not cfg.get("user_id"):
        return False
    token = cfg.get("access_token") or ""
    username = cfg.get("username") or ""
    password = cfg.get("app_password") or ""
    return bool(token or (username and password))


def remove_token_cache(addon=None) -> None:
    try:
        os.remove(os.path.join(profile_dir(addon), "token_cache.json"))
    except OSError:
        pass


def read_cached_token(addon=None) -> str:
    path = os.path.join(profile_dir(addon), "token_cache.json")
    try:
        with open(path, encoding="utf-8") as fh:
            parsed = json.load(fh)
    except Exception:
        return ""
    if isinstance(parsed, dict):
        token = parsed.get("token")
        if isinstance(token, str):
            return token
    return ""


def request_restart(addon=None) -> None:
    os.makedirs(profile_dir(addon), exist_ok=True)
    open(os.path.join(profile_dir(addon), ".restart_daemon"), "w").close()


def _apply_settings_to_addon(addon, server_url: str, user_id: str, username: str, password: str, token: str) -> None:
    for key, value in (
        ("server_url", server_url),
        ("user_id", user_id),
        ("username", username),
        ("app_password", password),
        ("access_token", token),
    ):
        try:
            addon.setSetting(key, value or "")
        except Exception:
            pass


def build_addon_config(addon=None) -> dict:
    addon = _addon(addon)
    path = config_path(addon)
    cfg = load_config(path, addon)
    previous_url = (cfg.get("server_url") or "").rstrip("/")
    server = (addon.getSetting("server_url") or DEFAULT_SERVER_URL).rstrip("/")
    if previous_url != server:
        cfg.pop("server_id", None)
    elif not previous_url:
        cfg.pop("server_id", None)
    cfg["server_url"] = server
    cfg["user_id"] = addon.getSetting("user_id") or ""
    cfg["username"] = addon.getSetting("username") or ""
    cfg["app_password"] = addon.getSetting("app_password") or ""
    cfg["access_token"] = addon.getSetting("access_token") or ""
    cfg["device_id"] = addon.getSetting("device_id") or "jellykodi-coreelec"
    for key, value in _infra_defaults(addon).items():
        cfg.setdefault(key, value)
    return cfg


def apply_addon_settings(addon=None, invalidate_token_cache: bool = True) -> dict:
    addon = _addon(addon)
    cfg = build_addon_config(addon)
    write_config(cfg, config_path(addon), addon)
    if invalidate_token_cache:
        remove_token_cache(addon)
    return cfg


def save_setup_result(
    server_url: str,
    server_id: str,
    result: dict | None = None,
    *,
    keep_account: bool = False,
    store_password: bool = True,
    username: str | None = None,
    password: str | None = None,
    restart: bool = True,
    addon=None,
) -> dict:
    addon = _addon(addon)
    path = config_path(addon)
    old = load_config(path, addon)
    result = result or {}
    cfg = dict(old)
    server_url = server_url.rstrip("/")
    if keep_account:
        token = old.get("access_token") or result.get("access_token") or read_cached_token(addon)
        user_id = old.get("user_id") or result.get("user_id") or ""
        if store_password:
            saved_user = old.get("username") or username or ""
            saved_pass = old.get("app_password") or password or ""
        else:
            saved_user = ""
            saved_pass = ""
    else:
        token = result.get("access_token") or ""
        user_id = result.get("user_id") or ""
        saved_user = (username or "") if store_password else ""
        saved_pass = (password or "") if store_password else ""
    cfg["server_url"] = server_url
    cfg["user_id"] = user_id
    cfg["username"] = saved_user
    cfg["app_password"] = saved_pass
    cfg["access_token"] = token
    resolved_server_id = server_id or result.get("server_id") or ""
    if resolved_server_id:
        cfg["server_id"] = resolved_server_id
    else:
        cfg.pop("server_id", None)
    cfg["device_id"] = old.get("device_id") or addon.getSetting("device_id") or "jellykodi-coreelec"
    for key, value in _infra_defaults(addon).items():
        cfg.setdefault(key, value)
    write_config(cfg, path, addon)
    remove_token_cache(addon)
    _apply_settings_to_addon(addon, server_url, user_id, saved_user, saved_pass, token)
    if restart:
        request_restart(addon)
    return cfg
