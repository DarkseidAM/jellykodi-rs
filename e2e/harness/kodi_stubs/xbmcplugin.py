"""Fake xbmcplugin — directory building recorded onto the recorder."""

from . import get_recorder

# Opaque sort token; the shim only records it, never interprets it.
SORT_METHOD_UNSORTED = 0


def setContent(handle, content):
    get_recorder().content.append({"handle": handle, "content": content})


def addDirectoryItems(handle, items, totalItems=0):
    # (url, listitem, is_folder) triples stored verbatim.
    get_recorder().directory_items.extend(list(items))


def addSortMethod(handle, method):
    get_recorder().sort_methods.append({"handle": handle, "method": method})


def endOfDirectory(handle, succeeded=True, updateListing=False, cacheToDisc=True):
    get_recorder().end_of_directory.append(
        {
            "handle": handle,
            "succeeded": succeeded,
            "updateListing": updateListing,
            "cacheToDisc": cacheToDisc,
        }
    )


def setResolvedUrl(handle, succeeded, listitem):
    get_recorder().resolved.append(
        {"handle": handle, "succeeded": succeeded, "listitem": listitem}
    )
