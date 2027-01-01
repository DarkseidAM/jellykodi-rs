"""Fake xbmcaddon — Addon() with Kodi string settings and addon info paths."""

from . import get_recorder

ADDON_ID = "plugin.video.jellykodi"


class Addon:
    def getAddonInfo(self, info_id):
        """'profile'/'path' resolved via translatePath; unknown ids return ''."""
        from .xbmcvfs import translatePath

        specials = {
            "profile": "special://profile",
            "path": f"special://home/addons/{ADDON_ID}",
        }
        special = specials.get(info_id)
        if special is None:
            return ""
        return translatePath(special)

    def getSetting(self, setting_id):
        """Kodi settings are STRINGS (defaults from resources/settings.xml)."""
        return str(get_recorder().settings.get(setting_id, ""))

    def setSetting(self, setting_id, value):
        get_recorder().settings[setting_id] = str(value)
