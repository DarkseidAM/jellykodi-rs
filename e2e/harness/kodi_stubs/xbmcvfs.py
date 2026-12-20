"""Fake xbmcvfs — special:// path translation onto the temp Kodi home."""

import os

from . import get_kodi_home


def translatePath(path):
    """Map special:// paths to the temp Kodi home; anything else passes through."""
    home = get_kodi_home()
    mapping = (
        ("special://home", home.root),
        ("special://profile", home.profile),
        ("special://database", home.database),
        ("special://temp", home.temp),
    )
    for special, target in mapping:
        if path == special:
            return str(target)
        if path.startswith(special + "/"):
            return os.path.join(str(target), path[len(special) + 1:])
    return path
