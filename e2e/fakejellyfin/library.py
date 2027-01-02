"""In-memory Jellyfin 12 library model for the e2e fake.

Pure data and query semantics — no HTTP here. ``FakeJellyfin`` (app.py) maps the
Jellyfin 12 endpoints onto this model and ``e2e/fixtures/library.py`` builds the
synthetic fixture set.

Query contracts the sidecar relies on:

* ``Fields=`` never changes the response shape — always the full item.
* ``UserData`` serializes ``LastPlayedDate`` whenever the item has play history.
  A NextUp episode can carry it while ``Played`` is false (a re-queued episode),
  which is why the live capture sees that leaf as a string (issue #24).
* Query envelopes always carry ``Items`` + ``StartIndex`` + ``TotalRecordCount``
  (Jellyfin 12 serializes both regardless of ``EnableTotalRecordCount``).
* ``Person,Studio,Genre,LiveTvChannel`` never appear in ``/Users/{uid}/Items``
  results (mirroring the sidecar's ``ExcludeItemTypes`` request).
* KodiSyncQueue deltas are consume-once and use the plugin's modern grouped
  form (``ItemsAdded`` / ``ItemsUpdated`` / ``UserDataChanged`` /
  ``ItemsRemoved`` — the real server's shape): the first ``kodisync_items``
  call after a mutation returns the pending delta; later calls return empty
  groups until the next mutation.  ``last_update`` is accepted for interface
  compatibility but is not used for filtering — the sidecar's watermark is its
  own wall clock while the fake stamps a logical clock, so timestamp gating
  would silently drop deltas.
"""

from __future__ import annotations

import copy
import datetime as _dt

#: Library types that never surface through ``/Users/{uid}/Items``.
ALWAYS_EXCLUDED_TYPES = frozenset({"Person", "Studio", "Genre", "LiveTvChannel"})

_BASE_TS = _dt.datetime(2025, 1, 1, 0, 0, 0, tzinfo=_dt.timezone.utc)

#: Delta label precedence when one pending change supersedes another.
_CHANGE_RANK = {"Added": 3, "Updated": 2, "UserDataChanged": 1}


def _iso(dt: _dt.datetime) -> str:
    return dt.isoformat(timespec="milliseconds").replace("+00:00", "Z")


def _truthy(value) -> bool:
    return str(value).strip().lower() in {"1", "true", "yes", "on"}


def _csv(value) -> list[str]:
    return [part.strip() for part in str(value or "").split(",") if part.strip()]


def _int(value, default=None):
    try:
        return int(str(value).strip())
    except (TypeError, ValueError):
        return default


def _norm_query(query: dict | None) -> dict:
    return {str(k): "" if v is None else str(v) for k, v in (query or {}).items()}


def _sort_value(item: dict, key: str):
    data = item.get("UserData") or {}
    if key in ("SortName", "Name"):
        return (item.get("SortName") or item.get("Name") or "").lower()
    if key == "DateCreated":
        return item.get("DateCreated") or ""
    if key == "DatePlayed":
        return data.get("LastPlayedDate") or ""
    if key == "PremiereDate":
        return item.get("PremiereDate") or ""
    if key == "IndexNumber":
        return item.get("IndexNumber") if item.get("IndexNumber") is not None else -1
    if key == "ParentIndexNumber":
        value = item.get("ParentIndexNumber")
        return value if value is not None else -1
    return (item.get("Name") or "").lower()


def sort_items(items: list[dict], sort_by: str | None, sort_order: str | None) -> list[dict]:
    """Deterministic multi-key sort; ties always break on ``Id`` for stable paging."""
    keys = _csv(sort_by) or ["SortName"]
    reverse = str(sort_order or "").strip().lower().startswith("desc")

    def key(item: dict):
        return (tuple(_sort_value(item, k) for k in keys), item.get("Id") or "")

    return sorted(items, key=key, reverse=reverse)


def _played_percentage(item: dict) -> int:
    """Watched percentage for the JF 12 UserData DTO (synthetic math)."""
    runtime = int(item.get("RunTimeTicks") or 0)
    position = int((item.get("UserData") or {}).get("PlaybackPositionTicks") or 0)
    if runtime <= 0:
        return 0
    return min(100, round(100 * position / runtime))


class Library:
    """Stateful in-memory item store with Jellyfin-ish query semantics."""

    def __init__(self, items: list[dict] | None = None):
        self._template = [copy.deepcopy(item) for item in (items or [])]
        self.reset()

    # ------------------------------------------------------------------ state

    def reset(self) -> None:
        """Restore the pristine fixture state and drop pending deltas."""
        self._items: dict[str, dict] = {}
        self._removed: dict[str, dict] = {}
        self._pending: dict[str, dict] = {}
        self._pending_removed: dict[str, str] = {}
        self._tick = 0
        for item in self._template:
            stored = copy.deepcopy(item)
            stored.setdefault(
                "UserData",
                {
                    "Played": False,
                    "PlayCount": 0,
                    "PlaybackPositionTicks": 0,
                    "LastPlayedDate": None,
                    "IsFavorite": False,
                },
            )
            self._stamp_userdata(stored)
            stored["DateModified"] = self._advance()
            self._items[stored["Id"]] = stored

    def state(self) -> dict:
        """JSON snapshot of the whole model (admin/debug surface)."""
        return {
            "items": [copy.deepcopy(i) for i in self._items.values()],
            "removed": [copy.deepcopy(r) for r in self._removed.values()],
            "last_update": _iso(_BASE_TS + _dt.timedelta(seconds=self._tick)),
        }

    def item(self, item_id: str) -> dict | None:
        found = self._items.get(item_id)
        return copy.deepcopy(found) if found is not None else None

    def views(self) -> dict:
        """``GET /Users/{uid}/Views``: server library folders in fixture order."""
        items = [
            i for i in self._items.values() if i.get("Type") == "CollectionFolder"
        ]
        return {
            "Items": [copy.deepcopy(i) for i in items],
            "StartIndex": 0,
            "TotalRecordCount": len(items),
        }

    # --------------------------------------------------------------- queries

    def items_for(self, query: dict) -> dict:
        """``GET /Users/{uid}/Items`` semantics."""
        q = _norm_query(query)
        items = self._query_pool(q)
        items = self._filter_types(items, q)
        ids = set(_csv(q.get("Ids")))
        if ids:
            items = [i for i in items if i["Id"] in ids]
        term = (q.get("SearchTerm") or "").strip().lower()
        if term:
            items = [i for i in items if term in (i.get("Name") or "").lower()]
        items = self._filter_userdata(items, q)
        items = self._filter_presence(items, q)
        items = sort_items(items, q.get("SortBy"), q.get("SortOrder"))
        return self._page(items, q)

    def resume_items(self, query: dict) -> dict:
        """``GET /UserItems/Resume`` semantics: in-progress videos."""
        q = _norm_query(query)
        items = [
            i
            for i in self._items.values()
            if int((i.get("UserData") or {}).get("PlaybackPositionTicks") or 0) > 0
            and i.get("MediaType", "Video") == "Video"
        ]
        items = self._filter_types(items, q)
        items = self._filter_presence(items, q)
        items = sort_items(items, q.get("SortBy") or "DatePlayed", q.get("SortOrder") or "Descending")
        return self._page(items, q)

    def next_up(self, query: dict) -> dict:
        """``GET /Shows/NextUp``: episodes following an in-progress episode.

        A resumable candidate (``PlaybackPositionTicks > 0``) is included by
        default (``EnableResumable`` absent or true) and excluded when
        ``EnableResumable=false``.

        Items are returned as stored, so the response ``UserData`` — including
        ``LastPlayedDate`` for a re-queued episode — comes from the fixture
        (issue #24).
        """
        q = _norm_query(query)
        # NextUp is per-series: partition the episodes so a same-numbered slot
        # in another series can never be selected for an in-progress episode.
        by_series: dict[str, list[dict]] = {}
        for episode in self._items.values():
            if episode.get("Type") == "Episode":
                by_series.setdefault(self._series_of(episode), []).append(episode)
        picked: list[dict] = []
        seen_slots: set[tuple] = set()
        for series_id, episodes in by_series.items():
            ordered = self._series_order(episodes)
            for pos, episode in enumerate(ordered):
                if not self._in_progress(episode):
                    continue
                for candidate in ordered[pos + 1 :]:
                    data = candidate.get("UserData") or {}
                    if data.get("Played"):
                        continue
                    if self._is_missing(candidate) or self._is_unaired(candidate):
                        continue
                    slot = (
                        series_id,
                        candidate.get("ParentIndexNumber"),
                        candidate.get("IndexNumber"),
                    )
                    if slot in seen_slots:
                        continue
                    seen_slots.add(slot)
                    picked.append(candidate)
                    break
        if not _truthy(q.get("EnableResumable", "true")):
            picked = [i for i in picked if not self._in_progress(i)]
        return self._page(picked, q)

    def movie_recommendations(self, query: dict) -> list[dict]:
        """``GET /Movies/Recommendations``: recommendation category groups.

        Ordered reverse-name so the fixture list differs from the fake's
        default ``SortBy=Random`` (name-ascending) list, with an overlapping
        prefix in the second category exercising consumer-side dedupe.
        """
        q = _norm_query(query)
        item_limit = _int(q.get("ItemLimit"), 20) or 20
        category_limit = _int(q.get("CategoryLimit"), 15) or 15
        movies = [
            item
            for item in self._items.values()
            if item.get("Type") == "Movie" and not self._is_missing(item)
        ]
        movies.sort(
            key=lambda item: ((item.get("Name") or "").lower(), item.get("Id") or ""),
            reverse=True,
        )
        pick = movies[:item_limit]
        if not pick:
            return []
        half = max(1, len(pick) // 2)
        groups = [
            {
                "RecommendationType": "SimilarToRecentlyPlayed",
                "BaselineItemName": pick[0].get("Name") or "",
                "CategoryId": "jf-rec-cat-1",
                "Items": copy.deepcopy(pick[:half]),
            },
            {
                "RecommendationType": "SimilarToLikedItem",
                "BaselineItemName": pick[0].get("Name") or "",
                "CategoryId": "jf-rec-cat-2",
                "Items": copy.deepcopy(pick[:1] + pick[half:]),
            },
        ]
        return groups[:category_limit]

    def latest_items(self, query: dict) -> list[dict]:
        """``GET /Users/{uid}/Items/Latest``: bare array, newest first."""
        q = _norm_query(query)
        items = self._filter_types(list(self._items.values()), q)
        items = sort_items(items, "DateCreated", "Descending")
        if _truthy(q.get("GroupItems", "false")):
            items = self._group_by_series(items)
        limit = _int(q.get("Limit"), 16)
        if limit is not None and limit > 0:
            items = items[:limit]
        return [copy.deepcopy(i) for i in items]

    def show_episodes(self, series_id: str, query: dict) -> dict:
        """``GET /Shows/{seriesId}/Episodes`` incl. the ``AdjacentTo`` window."""
        q = _norm_query(query)
        episodes = [
            i
            for i in self._items.values()
            if i.get("Type") == "Episode" and self._belongs_to_series(i, series_id)
        ]
        episodes = self._filter_presence(episodes, q)
        ordered = self._series_order(episodes)
        adjacent_to = (q.get("AdjacentTo") or "").strip()
        if adjacent_to:
            window = [copy.deepcopy(i) for i in self._adjacent_window(ordered, adjacent_to)]
            return {"Items": window, "StartIndex": 0, "TotalRecordCount": len(window)}
        return self._page(ordered, q)

    def media_segments(self, item_id: str) -> list[dict]:
        item = self._items.get(item_id)
        return copy.deepcopy((item or {}).get("MediaSegments") or [])

    def persons(self, query: dict | None = None) -> dict:
        q = _norm_query(query)
        items = [i for i in self._items.values() if i.get("Type") == "Person"]
        term = (q.get("SearchTerm") or "").strip().lower()
        if term:
            items = [i for i in items if term in (i.get("Name") or "").lower()]
        items = sort_items(items, q.get("SortBy") or "SortName", q.get("SortOrder"))
        return self._page(items, q)

    # ------------------------------------------------------------- mutations

    def mutate(self, op: str, **kw) -> dict | None:
        """Apply a mutation and enqueue its KodiSyncQueue delta.

        Supported ops: ``set_played``, ``set_position_ticks``, ``set_favorite``,
        ``add_item``, ``remove_item``, ``add_media_source``, ``touch_last_update``.
        """
        if op == "set_played":
            item = self._require(kw.get("id"))
            played = bool(kw.get("played", True))
            data = item.setdefault("UserData", {})
            data["Played"] = played
            if played:
                data["PlaybackPositionTicks"] = 0
                data["PlayCount"] = int(data.get("PlayCount") or 0) + 1
                data["LastPlayedDate"] = self._advance()
            else:
                data["PlayCount"] = max(0, int(data.get("PlayCount") or 0) - 1)
            return self._stamp(item, "UserDataChanged")
        if op == "set_position_ticks":
            item = self._require(kw.get("id"))
            ticks = int(kw.get("ticks", kw.get("position_ticks", 0)) or 0)
            data = item.setdefault("UserData", {})
            data["PlaybackPositionTicks"] = ticks
            return self._stamp(item, "UserDataChanged")
        if op == "set_favorite":
            item = self._require(kw.get("id"))
            favorite = bool(kw.get("favorite", True))
            data = item.setdefault("UserData", {})
            data["IsFavorite"] = favorite
            return self._stamp(item, "UserDataChanged")
        if op == "add_item":
            source = kw.get("item")
            if not isinstance(source, dict) or not source.get("Id"):
                raise ValueError("add_item requires an item dict with an Id")
            stored = copy.deepcopy(source)
            stored.setdefault("UserData", {})
            self._stamp_userdata(stored)
            stored["DateModified"] = self._advance()
            self._items[stored["Id"]] = stored
            self._pending_removed.pop(stored["Id"], None)
            return self._stamp(stored, "Added")
        if op == "remove_item":
            item = self._require(kw.get("id"))
            item_id = item["Id"]
            deleted = self._advance()
            self._items.pop(item_id, None)
            self._removed[item_id] = {"Id": item_id, "DateDeleted": deleted}
            self._pending.pop(item_id, None)
            self._pending_removed[item_id] = deleted
            return None
        if op == "add_media_source":
            item = self._require(kw.get("id"))
            source = kw.get("source")
            if not isinstance(source, dict) or not source.get("Id"):
                raise ValueError("add_media_source requires a source dict with an Id")
            sources = item.setdefault("MediaSources", [])
            sources.append(copy.deepcopy(source))
            item["MediaSourceCount"] = len(sources)
            return self._stamp(item, "Updated")
        if op == "touch_last_update":
            item_id = kw.get("id")
            if item_id:
                return self._stamp(self._require(item_id), "Updated")
            self._advance()
            return None
        raise ValueError(f"unknown mutation op: {op!r}")

    def kodisync_items(self, last_update: str) -> dict:
        """Consume-once KodiSyncQueue delta in the plugin's modern grouped form.

        ``ItemsAdded``/``ItemsUpdated`` carry item id strings,
        ``UserDataChanged`` carries one user-data object per item (the real
        server's field set), ``ItemsRemoved`` carries deleted id strings.
        ``last_update`` is not filtered on (see the module docstring).
        """
        pending = list(self._pending.values())
        removed = list(self._pending_removed.keys())
        self._pending.clear()
        self._pending_removed.clear()
        added = [e["ItemId"] for e in pending if e["Type"] == "Added"]
        updated = [e["ItemId"] for e in pending if e["Type"] == "Updated"]
        user_data_changed = [
            self._userdata_delta(e["ItemId"])
            for e in pending
            if e["Type"] == "UserDataChanged"
        ]
        return {
            "ItemsAdded": added,
            "ItemsUpdated": updated,
            "UserDataChanged": user_data_changed,
            "ItemsRemoved": removed,
        }

    def _userdata_delta(self, item_id: str) -> dict:
        """One modern ``UserDataChanged`` entry (synthetic values, real shape)."""
        item = self._items.get(item_id) or {}
        data = item.get("UserData") or {}
        return {
            "ItemId": item_id,
            "Key": data.get("Key") or f"jf-ud-{item_id}",
            "LastPlayedDate": data.get("LastPlayedDate"),
            "PlayCount": int(data.get("PlayCount") or 0),
            "PlaybackPositionTicks": int(data.get("PlaybackPositionTicks") or 0),
            "Played": bool(data.get("Played")),
            "IsFavorite": bool(data.get("IsFavorite")),
            "PlayedPercentage": data.get("PlayedPercentage")
            if data.get("PlayedPercentage") is not None
            else _played_percentage(item),
            "UnplayedItemCount": int(data.get("UnplayedItemCount") or 0),
        }

    # ------------------------------------------------------------- internals

    def _advance(self) -> str:
        self._tick += 1
        return _iso(_BASE_TS + _dt.timedelta(seconds=self._tick))

    def _require(self, item_id) -> dict:
        item = self._items.get(item_id)
        if item is None:
            raise ValueError(f"unknown item id: {item_id!r}")
        return item

    def _stamp_userdata(self, item: dict) -> None:
        """Fill the UserData fields JF 12 always serializes (synthetic values)."""
        data = item.setdefault("UserData", {})
        item_id = item["Id"]
        data.setdefault("ItemId", item_id)
        data.setdefault("Key", f"jf-ud-{item_id}")
        data.setdefault("PlayedPercentage", _played_percentage(item))
        data.setdefault("UnplayedItemCount", 0)

    def _stamp(self, item: dict, change: str) -> dict:
        # PlayedPercentage is derived from the position, so it must be
        # recomputed on every stamp (including set_played's position reset).
        data = item.setdefault("UserData", {})
        data["PlayedPercentage"] = _played_percentage(item)
        item["DateModified"] = self._advance()
        item_id = item["Id"]
        current = self._pending.get(item_id)
        if current is None or _CHANGE_RANK[change] > _CHANGE_RANK.get(current["Type"], 0):
            self._pending[item_id] = {
                "ItemId": item_id,
                "ItemType": item.get("Type") or "",
                "Type": change,
            }
        return copy.deepcopy(item)

    def _query_pool(self, q: dict) -> list[dict]:
        parent_id = (q.get("ParentId") or "").strip()
        recursive = _truthy(q.get("Recursive"))
        if parent_id:
            parent = self._items.get(parent_id)
            if parent is not None and parent.get("Type") == "BoxSet":
                wanted = {c.get("ItemId") for c in parent.get("LinkedChildren") or []}
                return [i for i in self._items.values() if i["Id"] in wanted]
            if recursive:
                return [i for i in self._items.values() if self._is_under(i, parent_id)]
            return [i for i in self._items.values() if i.get("ParentId") == parent_id]
        if recursive:
            return list(self._items.values())
        return [i for i in self._items.values() if not i.get("ParentId")]

    def _filter_types(self, items: list[dict], q: dict) -> list[dict]:
        include = set(_csv(q.get("IncludeItemTypes")))
        exclude = set(_csv(q.get("ExcludeItemTypes"))) | set(ALWAYS_EXCLUDED_TYPES)
        out = []
        for item in items:
            item_type = item.get("Type") or ""
            if include and item_type not in include:
                continue
            if item_type in exclude:
                continue
            out.append(item)
        return out

    @staticmethod
    def _filter_userdata(items: list[dict], q: dict) -> list[dict]:
        wanted = {f.lower() for f in _csv(q.get("Filters"))}
        if not wanted:
            return items
        out = []
        for item in items:
            data = item.get("UserData") or {}
            played = bool(data.get("Played"))
            favorite = bool(data.get("IsFavorite"))
            if "isfavorite" in wanted and not favorite:
                continue
            if "isplayed" in wanted and not played:
                continue
            if "isunplayed" in wanted and played:
                continue
            out.append(item)
        return out

    @staticmethod
    def _filter_presence(items: list[dict], q: dict) -> list[dict]:
        out = items
        for flag, predicate in (("IsMissing", Library._is_missing), ("IsVirtualUnaired", Library._is_unaired)):
            raw = q.get(flag)
            if raw is None or raw == "":
                continue
            want = _truthy(raw)
            out = [i for i in out if predicate(i) == want]
        return out

    @staticmethod
    def _is_missing(item: dict) -> bool:
        return bool(item.get("IsMissing"))

    @staticmethod
    def _is_unaired(item: dict) -> bool:
        return bool(item.get("IsVirtualUnaired"))

    @staticmethod
    def _in_progress(item: dict) -> bool:
        data = item.get("UserData") or {}
        return int(data.get("PlaybackPositionTicks") or 0) > 0 and not data.get("Played")

    def _is_under(self, item: dict, ancestor_id: str) -> bool:
        current = item
        for _ in range(16):
            parent_id = current.get("ParentId")
            if not parent_id:
                return False
            if parent_id == ancestor_id:
                return True
            current = self._items.get(parent_id) or {}
        return False

    def _belongs_to_series(self, item: dict, series_id: str) -> bool:
        if item.get("SeriesId") == series_id:
            return True
        season = self._items.get(item.get("ParentId") or "")
        return bool(season) and season.get("ParentId") == series_id

    def _series_of(self, item: dict) -> str:
        """The owning series id, resolved consistently for a whole season.

        A known season's own series identity wins, so an episode that carries
        only ``ParentId`` joins the same partition as its siblings even when
        their explicit ``SeriesId`` differs from the season's ``ParentId``.
        The episode's ``SeriesId`` is the fallback when the season is absent.
        """
        season = self._items.get(item.get("ParentId") or item.get("SeasonId") or "")
        if season:
            owner = season.get("SeriesId") or season.get("ParentId")
            if owner:
                return str(owner)
        return str(item.get("SeriesId") or "")

    @staticmethod
    def _series_order(items: list[dict]) -> list[dict]:
        def key(item: dict):
            return (
                item.get("ParentIndexNumber") if item.get("ParentIndexNumber") is not None else -1,
                item.get("IndexNumber") if item.get("IndexNumber") is not None else -1,
                item.get("Id") or "",
            )

        return sorted(items, key=key)

    @staticmethod
    def _adjacent_window(ordered: list[dict], target_id: str) -> list[dict]:
        """Previous, current and next episode slots around ``target_id``.

        Same-slot siblings (alternate versions) stay grouped so the client's
        ``AdjacentScan`` can skip them; the window spans whole slots.
        """
        index = next((n for n, i in enumerate(ordered) if i["Id"] == target_id), None)
        if index is None:
            return []
        slots: list[tuple] = []
        for item in ordered:
            slot = (item.get("ParentIndexNumber"), item.get("IndexNumber"))
            if slot not in slots:
                slots.append(slot)
        target_slot = (ordered[index].get("ParentIndexNumber"), ordered[index].get("IndexNumber"))
        slot_pos = slots.index(target_slot)
        window_slots = set(slots[max(0, slot_pos - 1) : slot_pos + 2])
        return [i for i in ordered if (i.get("ParentIndexNumber"), i.get("IndexNumber")) in window_slots]

    @staticmethod
    def _group_by_series(items: list[dict]) -> list[dict]:
        out = []
        seen: set[str] = set()
        for item in items:
            series_id = item.get("SeriesId")
            if series_id:
                if series_id in seen:
                    continue
                seen.add(series_id)
            out.append(item)
        return out

    def _page(self, items: list[dict], q: dict) -> dict:
        total = len(items)
        start = max(0, _int(q.get("StartIndex"), 0) or 0)
        limit = _int(q.get("Limit"), None)
        stop = start + limit if limit is not None and limit > 0 else None
        page = items[start:stop]
        # JF 12 serializes StartIndex + TotalRecordCount on every query
        # envelope regardless of EnableTotalRecordCount (verified against the
        # real server in the parity capture).
        return {
            "Items": [copy.deepcopy(i) for i in page],
            "StartIndex": start,
            "TotalRecordCount": total,
        }
