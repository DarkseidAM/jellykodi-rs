"""Hand-written fake `xbmc*` modules that RECORD every call.

The loader (e2e.harness.addon) calls `configure(kodi_home=..., recorder=...)`
before each addon invocation; every stub module reads this shared state at
call time, so the stubs always act on the current recorder and Kodi home.
"""

_STATE = {"kodi_home": None, "recorder": None}


def configure(kodi_home=None, recorder=None):
    """Point every stub module at this Kodi home + recorder."""
    _STATE["kodi_home"] = kodi_home
    _STATE["recorder"] = recorder
    return _STATE


def state():
    """The live {kodi_home, recorder} wiring; raises before configure()."""
    if _STATE["kodi_home"] is None or _STATE["recorder"] is None:
        raise RuntimeError(
            "kodi_stubs not configured; call configure(kodi_home=..., recorder=...) first"
        )
    return _STATE


def get_recorder():
    return state()["recorder"]


def get_kodi_home():
    return state()["kodi_home"]
