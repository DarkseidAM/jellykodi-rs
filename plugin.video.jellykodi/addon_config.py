from __future__ import annotations

import json
import os
import stat
import subprocess
import uuid
from contextlib import contextmanager
from urllib.parse import urlparse

try:
    import fcntl
except ImportError:  # pragma: no cover - Kodi on Linux always has fcntl
    fcntl = None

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


class ConfigError(Exception):
    """Raised when an existing config.json cannot be read or parsed."""


class RebuildConfirmationRequired(Exception):
    """Raised when a manual identity change needs rebuild confirmation."""


class RebuildConfirmationCancelled(Exception):
    """Raised when the user declines the rebuild confirmation."""


def load_config(path: str | None = None, addon=None) -> dict:
    path = path or config_path(addon)
    try:
        with open(path, encoding="utf-8") as fh:
            loaded = json.load(fh)
    except FileNotFoundError:
        return {}
    except (OSError, ValueError) as exc:
        raise ConfigError(f"Failed to read {path}: {exc}") from exc
    if not isinstance(loaded, dict):
        raise ConfigError(f"Configuration in {path} is not a JSON object")
    return loaded


@contextmanager
def _config_lock(path: str):
    directory = os.path.dirname(path) or "."
    os.makedirs(directory, exist_ok=True)
    lock_path = path + ".lock"
    with open(lock_path, "a+", encoding="utf-8") as lock_fh:
        if fcntl is not None:
            fcntl.flock(lock_fh.fileno(), fcntl.LOCK_EX)
        try:
            yield
        finally:
            if fcntl is not None:
                fcntl.flock(lock_fh.fileno(), fcntl.LOCK_UN)


class ConfigDurabilityError(ConfigError):
    """Raised when config.json was replaced on disk but directory fsync failed."""


def _write_config_unlocked(cfg: dict, path: str) -> None:
    directory = os.path.dirname(path) or "."
    os.makedirs(directory, exist_ok=True)
    tmp = os.path.join(directory, f".config.json.tmp.{os.getpid()}")
    try:
        os.unlink(tmp)
    except FileNotFoundError:
        pass
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    replaced = False
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            json.dump(cfg, fh, indent=2)
            fh.flush()
            os.fsync(fh.fileno())
        os.chmod(tmp, 0o600)
        os.replace(tmp, path)
        replaced = True
        dir_fd = os.open(directory, os.O_RDONLY)
        try:
            os.fsync(dir_fd)
        finally:
            os.close(dir_fd)
    except Exception as exc:
        if not replaced:
            try:
                os.unlink(tmp)
            except OSError:
                pass
            raise
        raise ConfigDurabilityError(
            f"Configuration was written to {path}, but directory fsync failed: {exc}"
        ) from exc


def write_config(cfg: dict, path: str | None = None, addon=None) -> None:
    path = path or config_path(addon)
    with _config_lock(path):
        _write_config_unlocked(cfg, path)


def ensure_config_file(path: str, addon=None) -> bool:
    """Bootstrap config.json from Kodi settings under the shared lock.

    Reads and rebuilds inside one lock so a concurrent wizard save cannot be
    overwritten by a candidate built from stale state. Raises ConfigError when
    an existing file cannot be parsed; callers must leave it unchanged.
    """
    addon = _addon(addon)
    with _config_lock(path):
        cfg = load_config(path, addon)
        if config_complete(cfg):
            return True
        candidate = build_addon_config(addon)
        if not config_complete(candidate):
            return False
        _write_config_unlocked(candidate, path)
        return True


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


def normalize_user_id(value: str) -> str:
    return (value or "").replace("-", "").replace("{", "").replace("}", "").lower()


def config_complete(cfg: dict | None) -> bool:
    if not isinstance(cfg, dict):
        return False
    raw_url = cfg.get("server_url")
    if not isinstance(raw_url, str):
        return False
    server_url = raw_url.strip().rstrip("/")
    if not server_url or server_url == DEFAULT_SERVER_URL:
        return False
    if any(ch.isspace() for ch in server_url):
        return False
    try:
        parsed = urlparse(server_url)
        hostname = parsed.hostname
        _ = parsed.port
    except ValueError:
        return False
    if parsed.scheme not in ("http", "https") or not hostname:
        return False
    if not cfg.get("user_id"):
        return False
    token = cfg.get("access_token") or ""
    username = cfg.get("username") or ""
    password = cfg.get("app_password") or ""
    return bool(token or (username and password))


def token_cache_path(cfg: dict | None = None, addon=None) -> str:
    if cfg is None:
        try:
            cfg = load_config(addon=addon)
        except ConfigError:
            cfg = {}
    raw = cfg.get("token_cache_path") if isinstance(cfg, dict) else None
    if isinstance(raw, str) and raw != "":
        return raw
    return os.path.join(profile_dir(addon), "token_cache.json")


def remove_token_cache(addon=None, cfg: dict | None = None) -> None:
    try:
        os.remove(token_cache_path(cfg, addon))
    except OSError:
        pass


def read_cached_token(addon=None) -> str:
    path = token_cache_path(addon=addon)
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


def _token_cache_fresh(addon=None, cfg: dict | None = None) -> bool:
    cache_path = token_cache_path(cfg, addon)
    try:
        cache_mtime = os.path.getmtime(cache_path)
    except OSError:
        return False
    try:
        cfg_mtime = os.path.getmtime(config_path(addon))
    except OSError:
        return True
    return cache_mtime >= cfg_mtime


def load_active_cached_token(
    server_url: str,
    server_id: str | None,
    user_id: str,
    device_id: str,
    addon=None,
    cfg: dict | None = None,
) -> str:
    """Resolve token_cache.json with the same freshness/identity rules as the daemon.

    A stale or foreign cache entry (different server/user/device) is rejected instead
    of being promoted into config.json.
    """
    if not _token_cache_fresh(addon, cfg):
        return ""
    path = token_cache_path(cfg, addon)
    try:
        with open(path, encoding="utf-8") as fh:
            parsed = json.load(fh)
    except Exception:
        return ""
    if not isinstance(parsed, dict):
        return ""
    token = parsed.get("token")
    if not isinstance(token, str) or not token:
        return ""
    configured_server_id = str(server_id or "").strip()
    raw_cached_server_id = parsed.get("server_id")
    cached_server_id = (
        raw_cached_server_id.strip() if isinstance(raw_cached_server_id, str) else ""
    )
    server_id_mismatch = bool(
        configured_server_id
        and cached_server_id
        and configured_server_id != cached_server_id
    )
    server_id_match = bool(
        configured_server_id
        and cached_server_id
        and configured_server_id == cached_server_id
    )
    raw_cached_url = parsed.get("server_url")
    cached_url = (
        raw_cached_url.rstrip("/") if isinstance(raw_cached_url, str) else ""
    )
    identity_ok = (not server_id_mismatch) and (
        server_id_match or cached_url == (server_url or "").rstrip("/")
    )
    if not identity_ok:
        return ""
    raw_cached_user = parsed.get("user_id")
    cached_user = raw_cached_user if isinstance(raw_cached_user, str) else ""
    if normalize_user_id(cached_user) != normalize_user_id(user_id):
        return ""
    raw_cached_device = parsed.get("device_id")
    cached_device = raw_cached_device if isinstance(raw_cached_device, str) else ""
    if cached_device != device_id:
        return ""
    return token


def resolve_keep_token(
    existing_cfg: dict,
    server_url: str,
    server_id: str | None,
    user_id: str,
    addon=None,
) -> str:
    device_id = (
        existing_cfg.get("device_id")
        or _addon(addon).getSetting("device_id")
        or "jellykodi-coreelec"
    )
    return load_active_cached_token(
        server_url,
        server_id or existing_cfg.get("server_id") or "",
        user_id,
        device_id,
        addon=addon,
        cfg=existing_cfg,
    )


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


def _map_library_snapshot(map_db_path: str) -> dict:
    empty = {"present": False, "count": 0, "server_id": "", "user_id": ""}
    unknown = {"present": True, "count": 1, "server_id": "", "user_id": ""}
    if not map_db_path:
        return empty
    try:
        st = os.stat(map_db_path)
    except FileNotFoundError:
        return empty
    except OSError:
        return unknown
    if not stat.S_ISREG(st.st_mode):
        return unknown
    try:
        import sqlite3
        from pathlib import Path

        uri = Path(os.path.abspath(map_db_path)).as_uri() + "?mode=ro"
        conn = sqlite3.connect(uri, uri=True)
    except Exception:
        return unknown
    try:
        count = 0
        count_error = False
        try:
            count = int(conn.execute("SELECT COUNT(*) FROM map").fetchone()[0] or 0)
        except Exception as exc:
            if "no such table" not in str(exc).lower():
                count_error = True
        rows = {}
        meta_error = False
        try:
            rows = dict(
                conn.execute(
                    "SELECT k, v FROM meta WHERE k IN ('server_id', 'user_id')"
                ).fetchall()
            )
        except Exception as exc:
            if "no such table" not in str(exc).lower():
                meta_error = True
        if count_error or meta_error:
            return {
                "present": True,
                "count": max(count, 1),
                "server_id": "",
                "user_id": "",
            }

        return {
            "present": True,
            "count": count,
            "server_id": str(rows.get("server_id") or ""),
            "user_id": str(rows.get("user_id") or ""),
        }
    except Exception:
        return {"present": True, "count": 1, "server_id": "", "user_id": ""}
    finally:
        conn.close()


def _map_has_library_identity(map_db_path: str) -> bool:
    snapshot = _map_library_snapshot(map_db_path)
    return bool(snapshot.get("server_id") and snapshot.get("user_id"))


def _probe_server_id(url: str, timeout: float = 8.0) -> str:
    try:
        proc = subprocess.run(
            [binary_path(), "setup", "probe", "--url", url],
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
    except Exception:
        return ""
    lines = [line for line in (proc.stdout or "").splitlines() if line.strip()]
    if proc.returncode != 0 or not lines:
        return ""
    try:
        payload = json.loads(lines[-1])
    except Exception:
        return ""
    if not isinstance(payload, dict):
        return ""
    server = payload.get("server")
    if not isinstance(server, dict):
        return ""
    return str(server.get("id") or "")


def build_addon_config(addon=None, confirm_rebuild=None) -> dict:
    addon = _addon(addon)
    path = config_path(addon)
    cfg = load_config(path, addon)
    previous_url = (cfg.get("server_url") or "").rstrip("/")
    previous_user = cfg.get("user_id") or ""
    previous_complete = config_complete(cfg)
    server = (addon.getSetting("server_url") or DEFAULT_SERVER_URL).rstrip("/")
    user_id = addon.getSetting("user_id") or ""
    if previous_url != server:
        cfg.pop("server_id", None)
    elif not previous_url:
        cfg.pop("server_id", None)
    cfg["server_url"] = server
    cfg["user_id"] = user_id
    cfg["username"] = addon.getSetting("username") or ""
    cfg["app_password"] = addon.getSetting("app_password") or ""
    cfg["access_token"] = addon.getSetting("access_token") or ""
    cfg["device_id"] = addon.getSetting("device_id") or "jellykodi-coreelec"
    for key, value in _infra_defaults(addon).items():
        cfg.setdefault(key, value)
    changed_url = previous_complete and previous_url != server
    changed_user = previous_complete and (
        normalize_user_id(previous_user) != normalize_user_id(user_id)
    )
    snapshot = _map_library_snapshot(cfg.get("map_db_path") or "")
    has_identity = bool(snapshot.get("server_id") and snapshot.get("user_id"))
    populated = bool(snapshot.get("present") and int(snapshot.get("count") or 0) > 0)
    if (changed_url or changed_user) and not has_identity:
        if populated:
            if confirm_rebuild is None:
                raise RebuildConfirmationRequired()
            if not confirm_rebuild():
                raise RebuildConfirmationCancelled()
        cfg["pending_library_rebuild"] = True
        cfg["pending_library_rebuild_generation"] = uuid.uuid4().hex
    elif (changed_url or changed_user) and has_identity:
        stored_server = str(snapshot.get("server_id") or "")
        stored_user = str(snapshot.get("user_id") or "")
        identity_changed = normalize_user_id(stored_user) != normalize_user_id(
            user_id
        )
        if changed_url:
            probed = _probe_server_id(server)
            if not probed or probed != stored_server:
                identity_changed = True
        if identity_changed and populated:
            if confirm_rebuild is None:
                raise RebuildConfirmationRequired()
            if not confirm_rebuild():
                raise RebuildConfirmationCancelled()
            cfg["pending_library_rebuild"] = True
            cfg["pending_library_rebuild_generation"] = uuid.uuid4().hex
    if (changed_url or changed_user) and cfg.get("pending_library_rebuild"):
        cfg["pending_library_rebuild_generation"] = uuid.uuid4().hex
    return cfg


def apply_addon_settings(
    addon=None, invalidate_token_cache: bool = True, confirm_rebuild=None
) -> dict:
    addon = _addon(addon)
    path = config_path(addon)
    with _config_lock(path):
        cfg = build_addon_config(addon, confirm_rebuild=confirm_rebuild)
        _write_config_unlocked(cfg, path)
        if invalidate_token_cache:
            remove_token_cache(addon, cfg)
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
    rebuild_library: bool = False,
    restart: bool = True,
    expected_server_url: str | None = None,
    expected_user_id: str | None = None,
    expected_server_id: str | None = None,
    addon=None,
) -> dict:
    addon = _addon(addon)
    path = config_path(addon)
    with _config_lock(path):
        old = load_config(path, addon)
        if (
            expected_server_url is not None
            and (old.get("server_url") or "").rstrip("/")
            != expected_server_url.rstrip("/")
        ) or (
            expected_user_id is not None
            and (old.get("user_id") or "") != expected_user_id
        ) or (
            expected_server_id is not None
            and (old.get("server_id") or "") != expected_server_id
        ):
            raise ValueError(
                "Configuration changed while setup was open; re-run the setup wizard."
            )
        result = result or {}
        cfg = dict(old)
        server_url = server_url.rstrip("/")
        resolved_server_id = server_id or result.get("server_id") or ""
        if keep_account:
            user_id = old.get("user_id") or result.get("user_id") or ""
            cached = resolve_keep_token(
                old,
                old.get("server_url") or server_url,
                resolved_server_id or old.get("server_id"),
                user_id,
                addon=addon,
            )
            token = cached or result.get("access_token") or old.get("access_token") or ""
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
        if not (saved_user and saved_pass):
            saved_user = ""
            saved_pass = ""
        cfg["server_url"] = server_url
        cfg["user_id"] = user_id
        cfg["username"] = saved_user
        cfg["app_password"] = saved_pass
        cfg["access_token"] = token
        if resolved_server_id:
            cfg["server_id"] = resolved_server_id
        else:
            cfg.pop("server_id", None)
        old_server_id = old.get("server_id") or ""
        new_server_id = str(cfg.get("server_id") or "")
        both_ids_present = bool(old_server_id and new_server_id)
        same_pending_target = bool(
            old.get("pending_library_rebuild")
            and normalize_user_id(old.get("user_id") or "")
            == normalize_user_id(user_id)
            and (
                (both_ids_present and old_server_id == new_server_id)
                or (
                    not both_ids_present
                    and (old.get("server_url") or "").rstrip("/") == server_url
                )
            )
        )
        if rebuild_library or (old.get("pending_library_rebuild") and not same_pending_target):
            cfg["pending_library_rebuild"] = True
            cfg["pending_library_rebuild_generation"] = uuid.uuid4().hex
        cfg["device_id"] = (
            old.get("device_id") or addon.getSetting("device_id") or "jellykodi-coreelec"
        )
        for key, value in _infra_defaults(addon).items():
            cfg.setdefault(key, value)
        if not config_complete(cfg):
            raise ValueError(
                "Setup did not produce a complete configuration; the previous configuration was kept."
            )
        durability_err = None
        try:
            _write_config_unlocked(cfg, path)
        except ConfigDurabilityError as exc:
            durability_err = exc
        remove_token_cache(addon, cfg)
        _apply_settings_to_addon(addon, server_url, user_id, saved_user, saved_pass, token)
        if restart:
            request_restart(addon)
        if durability_err is not None:
            raise durability_err
        return cfg
