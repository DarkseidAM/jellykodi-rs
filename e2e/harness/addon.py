"""Headless addon loader: exec the real addon Python against the fake xbmc*.

default.py binds HANDLE and ADDON at import time, so every invocation MUST get
a fresh module load — load_addon_module execs a new module each call and is
never reused across invocations.
"""

import importlib.util, sys
from urllib.parse import urlencode

STUB_NAMES = ("xbmc", "xbmcaddon", "xbmcgui", "xbmcplugin", "xbmcvfs")

def load_addon_module(name, addon_dir, argv, recorder, listitem=None):
    from e2e.harness.kodi_stubs import configure
    configure(kodi_home=recorder.kodi_home, recorder=recorder)
    for stub in STUB_NAMES:
        sys.modules[stub] = importlib.import_module(f"e2e.harness.kodi_stubs.{stub}")
    sys.argv = list(argv)
    if listitem is not None:
        sys.listitem = listitem
    sys.path.insert(0, str(addon_dir))
    spec = importlib.util.spec_from_file_location(f"jellykodi_{name}", addon_dir / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module

def run_plugin(addon_dir, recorder, query, argv3="", handle=42):
    argv = ["plugin://plugin.video.jellykodi", str(handle), "?" + urlencode(query), argv3]
    module = load_addon_module("default", addon_dir, argv, recorder)
    try:
        module.main()
    except Exception:
        module._fail_dir()
    return module
