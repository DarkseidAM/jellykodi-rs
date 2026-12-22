#!/usr/bin/env python3
"""Shape-only capture of the Jellyfin 12 surface for fake-vs-real parity.

Read-only by construction: every probe is a ``GET`` except a single
``POST /Items/{id}/PlaybackInfo`` per probed item — that endpoint is a probe
("what sources would this item offer?") and starts no playback.  Nothing else
is posted and nothing on the server is mutated.

Output contract (Task 16 brief, Step 1)
---------------------------------------
Each endpoint writes ``<out>/<endpoint>.json``: a *sorted JSON list* of
``"<json.path>:<type>"`` strings produced by :func:`shape`, where ``<type>`` is
one of ``str`` / ``int`` / ``float`` / ``bool`` / ``NoneType`` / ``array``.
Only field-name paths and type names may appear — never values.

Dynamic-key normalization (the ``<key>`` rule)
---------------------------------------------
JSON objects in Jellyfin responses are keyed by two different things:

* **static schema field names** (``Name``, ``UserData``, ``CommunityRating``…) —
  schema, kept by name; and
* **dynamic data keys** — e.g. ``UserItemDataMap`` is keyed by *user id*,
  ``ProviderIds`` by provider name, ``ImageTags``/``ImageBlurHashes`` by image
  type/tag.  Those keys are VALUES and must never reach the output.

The rule implemented here (the brief's ``shape()`` carries NO allowlist —
field-name paths are the sanctioned output; only demonstrably dynamic keys are
mandated to collapse).  A dict key is rewritten to the placeholder ``<key>`` iff
:func:`is_dynamic_key` proves it is data:

1. its parent field is in :data:`DYNAMIC_MAPS` — those maps are keyed by data
   BY RULE (``ProviderIds``, ``ImageTags``, ``ImageBlurHashes``,
   ``UserItemDataMap``, ``RequiredHttpHeaders``); or
2. its string is ID-shaped regardless of container — GUID-ish
   (``[0-9a-fA-F-]{20,}``), an IMDb id (``tt\\d+``) or a bare numeric id — the
   ids-used-as-map-keys vectors — or it exactly equals a captured token/uid
   value (a secret is never echoed even as a key); or
3. it cannot be a schema name at all (it fails the field-name grammar the
   output gate enforces) — data by elimination.

**A key/value coincidence is never evidence.**  A name-shaped key is a static
field name and is kept even when the very same string appears among the
response values: enum/flag vocab like ``LockedFields`` entries or
``DisplayOrder: "PremiereDate"`` must not vacate the same-named field
(``Items[].PremiereDate``).  Keys are judged by key *shape* and container,
never by run-wide value equality — that coincidence blindness is exactly what
this rule refuses to (re-)introduce.  Conversely an ID-shaped key collapses
even when it also looks like a name (``tt0133093``) and a captured token/uid
key collapses even when name-shaped: the values-as-keys vectors win on
overlap.

There is NO schema allowlist: a response field the fake does not model keeps
its name, so real-only fields surface in the parity diff instead of collapsing
into an anonymous ``<key>``.  ``SCHEMA`` (regenerate with ``--emit-schema``)
is the reference *vocabulary* used by the leak guard below — never a capture
filter.

Because the placeholder participates in paths (``UserItemDataMap.<key>:str``),
the structural shape survives while no real key/value can.  Children of a
placeholder key keep their static field names
(``UserItemDataMap.<key>.Played:bool``) — only the dynamic key itself
collapses.

Leak prevention (asserted before any file is written)
----------------------------------------------------
While capturing, every scalar value seen (ids, titles, names, media file
paths, …) is collected into the denylist's value corpus, and every dict key
the rule above rewrites (dynamic value-keys — they are data, not schema) into
its key corpus.  The API token, the user id and the server hostname join as
secrets.  Before writing, every output line is checked:

* **grammar**: each line must match ``path:type`` where every path segment is a
  field name, ``<key>`` or ``[]`` and the type is one of the six type names —
  structurally impossible to carry a non-schema key;
* **secrets** (token / user id / hostname, any length >= 4): must not appear as
  a substring of any line;
* **value tiers** (unchanged guarantee — no VALUE may appear in output): long
  values (>= 12 chars: titles, paths, GUIDs, urls) must not appear as a
  substring of any line; short values (3..11 chars) must not appear as a whole
  path segment.  These fire on values — including a value that happens to
  equal a kept field name, which aborts LOUDLY (never silent blindness) —
  unless the string is schema vocabulary (the exemption below);
* **key tier**: dynamic value-keys and secrets must not appear as a whole path
  segment (3..11 chars) or, at >= 12 chars, as a substring.  Its needles are
  dynamic data and secrets ONLY: the collapse rule never rewrites a static
  field name, so a static field name can never enter the key corpus and can
  never trip this tier.

Before scanning, denylist entries that occur as a **substring** of some schema
vocabulary word (schema words, type names, ``<key>``, ``[]``) are exempt —
equality included, proper substrings too (a value ``Play`` is exempt because it
occurs inside the schema word ``Played``).  Rationale: a string carried inside
a sanctioned schema word is indistinguishable from the schema at that scope —
a ``LockedFields`` value ``CommunityRating`` is the same string as the field
name ``CommunityRating``, and the output legitimately carries the name.  This
exemption is deliberately broader than exact equality and is documented here
and in :func:`assert_no_leaks` exactly as implemented.  Any hit aborts
loudly (exit 1) before anything is written.  After each file is written it is
re-read and re-checked against the same denylist, so the *serialized* output
is verified too.

Usage
-----
    JF_URL=... JF_TOKEN=... python3 e2e/parity/capture_shapes.py --out DIR

``JF_USER_ID`` may be supplied via env; otherwise the user id is discovered at
runtime (``GET /Users``, first entry) and used only inside request URLs — it is
never echoed.  ``--emit-schema`` is an authoring mode that boots the in-repo
fake (aiohttp) and prints the current ``SCHEMA`` block; the normal capture is
stdlib-only and never touches the fake.
"""

from __future__ import annotations

import argparse
import datetime as _dt
import json
import os
import re
import sys
import urllib.error
import urllib.parse
import urllib.request

# ---------------------------------------------------------------- shape()

DYN = "<key>"
TYPE_NAMES = ("str", "int", "float", "bool", "NoneType", "array")

#: Dict fields keyed by *data* (value-as-key vectors).  Their keys are always
#: normalized to ``<key>`` regardless of key shape — data-keyed BY RULE.
DYNAMIC_MAPS = frozenset(
    {"ProviderIds", "ImageTags", "ImageBlurHashes", "UserItemDataMap", "RequiredHttpHeaders"}
)

#: ID-shaped keys are dynamic BY SHAPE regardless of container: GUID-ish
#: strings (``[0-9a-fA-F-]{20,}``), IMDb ids (``tt\\d+``) and bare numeric ids
#: are ids used as map keys — data, never schema.
_ID_KEY_RE = re.compile(r"[0-9a-fA-F-]{20,}|tt[0-9]+|[0-9]+")

#: A key that can be a schema field name at all — the same segment class the
#: output grammar accepts.  Anything failing it is data by elimination.
_NAME_KEY_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")


def is_dynamic_key(key, id_values=frozenset()) -> bool:
    """True iff ``key`` is a demonstrably dynamic data key (never a field name).

    The collapse rule (module docstring): a key is dynamic iff

    1. it exactly equals a captured token/uid value (``id_values`` — the run's
       secrets used as keys are never echoed), or
    2. it is ID-shaped: GUID-ish (``[0-9a-fA-F-]{20,}``), IMDb ``tt\\d+``, or a
       bare numeric id — ids used as map keys, regardless of container; or
    3. it cannot be a schema name at all (it fails the field-name grammar the
       output gate enforces) — data by elimination.

    **A key/value coincidence is never evidence.**  A name-shaped key is a
    static field name and is NEVER collapsed, even when the same string
    appears among the response values (enum/flag vocab like ``LockedFields``
    entries or ``DisplayOrder: "PremiereDate"``).  Where the classes overlap
    the values-as-keys vectors win: ``tt0133093`` and a name-shaped token/uid
    key collapse even though they are also name-shaped.
    """
    s = str(key)
    if s in id_values:
        return True
    if _ID_KEY_RE.fullmatch(s):
        return True
    return not _NAME_KEY_RE.fullmatch(s)


def _cat(prefix: str, key: str) -> str:
    return f"{prefix}.{key}" if prefix else key


def shape(value, prefix="", id_values=frozenset()) -> set:
    """Brief contract (Task 16 Step 1) + dynamic-key normalization.

    Returns the set of ``"<json.path>:<type>"`` strings for ``value``.  With
    the default ``id_values`` this is the brief's verbatim recursion plus the
    dynamic-key rule: a dict key is rewritten to the ``<key>`` placeholder iff
    it is inside a :data:`DYNAMIC_MAPS` field or :func:`is_dynamic_key` proves
    it is data.  A static field name is kept even when the same string appears
    among the response values — a plain key/value coincidence is never
    evidence of a dynamic key.  ``id_values`` carries the captured token/uid
    values (never echoed even as keys); there is no schema allowlist.
    """
    out = set()
    if isinstance(value, dict):
        for k, v in value.items():
            last = prefix.rsplit(".", 1)[-1].removesuffix("[]")
            dynamic = last in DYNAMIC_MAPS or is_dynamic_key(k, id_values)
            out |= shape(v, _cat(prefix, DYN if dynamic else k), id_values)
    elif isinstance(value, list):
        out.add(f"{prefix}[]:array")
        for v in value:
            out |= shape(v, f"{prefix}[]", id_values)
    else:
        out.add(f"{prefix}:{type(value).__name__}")
    return out


def key_paths(value, prefix="") -> set:
    """Every static dict-key path and list-marker path in ``value`` (schema mining)."""
    out = set()
    if isinstance(value, dict):
        for k, v in value.items():
            last = prefix.rsplit(".", 1)[-1].removesuffix("[]")
            if last in DYNAMIC_MAPS or is_dynamic_key(k):
                continue  # data-keyed level: keys are data, never schema
            path = _cat(prefix, k)
            out.add(path)
            out |= key_paths(v, path)
    elif isinstance(value, list):
        out.add(f"{prefix}[]")
        for v in value:
            out |= key_paths(v, f"{prefix}[]")
    return out


# ---------------------------------------------------------- schema mining

def _emit_schema() -> None:
    """Authoring mode: boot the fake and print the SCHEMA block to paste in."""
    repo_root = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    sys.path.insert(0, repo_root)
    import asyncio

    from e2e.fakejellyfin.app import start_fake
    from e2e.fixtures.library import build_library

    fake = asyncio.run(start_fake(build_library()))
    try:
        ctx = discover(fake.base_url, token="", user_id="test-user")
        schema = {}
        for probe in build_probes(ctx):
            if probe.prime_fake:
                _prime_fake(fake)
            resp = request(fake.base_url, "", probe.for_fake())
            paths = key_paths(resp)
            schema.setdefault(probe.file, set()).update(paths)
        for name in sorted(schema):
            entries = ",\n        ".join(repr(p) for p in sorted(schema[name]))
            print(f"    {name!r}: frozenset((\n        {entries},\n    )),")
    finally:
        asyncio.run(fake.close())


def collect_responses(base: str, token: str, ctx: dict, for_fake: bool, prime_hook=None) -> list:
    """Run every probe and return ``[(file, parsed response)]`` in probe order.

    ``for_fake=True`` uses each probe's fake-side mapping (``Probe.for_fake``);
    ``prime_hook`` (called before the KodiSyncQueue probe) lets the caller stage
    the fake's consume-once delta.
    """
    responses = []
    for probe in build_probes(ctx):
        if probe.prime_fake and prime_hook is not None:
            prime_hook()
        target = probe.for_fake() if for_fake else probe
        if not for_fake and probe.file == KODI_DELTA_FILE:
            responses.append((probe.file, kodi_delta(base, token, probe)))
            continue
        responses.append((probe.file, request(base, token, target)))
    return responses


def collect_shapes(base: str, token: str, ctx: dict, for_fake: bool, prime_hook=None) -> dict:
    """Collect ``{file: shape entries}`` (no leak checks).

    Shaping is single-pass: the dynamic-key rule (:func:`is_dynamic_key`) is
    self-contained — it judges keys by shape, container and the captured
    token/uid, never by run-wide value coincidence.
    """
    responses = collect_responses(base, token, ctx, for_fake, prime_hook)
    id_values = {v for v in (token, ctx.get("uid")) if v}
    files: dict = {}
    for name, resp in responses:
        files.setdefault(name, set()).update(shape(resp, id_values=id_values))
    return files


def _prime_fake(fake) -> None:
    """Give the fake's consume-once KodiSyncQueue delta entries in every modern
    group (ItemsAdded / ItemsUpdated / UserDataChanged / ItemsRemoved) so its
    response shape matches the real server's live delta window (a fresh fake
    has an empty pending delta)."""
    fake.library.mutate("add_item", item={
        "Id": "jf-parity-probe", "Type": "Movie", "MediaType": "Video", "Name": "JF Parity Probe",
    })
    fake.library.mutate("touch_last_update", id="jf-ep-a")
    fake.library.mutate("set_favorite", id="jf-movie-2160", favorite=True)
    fake.library.mutate("remove_item", id="jf-ep-unaired")


# ---------------------------------------------------------------- probes

class Probe:
    __slots__ = ("file", "method", "path", "query", "body", "prime_fake", "alias")

    def __init__(self, file, method, path, query=(), body=None, prime_fake=False, alias=None):
        self.file = file
        self.method = method
        self.path = path
        self.query = list(query)
        self.body = body
        self.prime_fake = prime_fake
        self.alias = alias

    def for_fake(self):
        """The probe used against the FAKE for this file.

        One documented mapping: ``IncludeItemTypes=Person`` on
        ``/Users/{uid}/Items`` is probed on the real server, but the fake models
        the Person surface at ``GET /Persons`` (the client's actual person
        endpoint — its Items queries always send ``ExcludeItemTypes=Person``),
        so the fake side of that file is collected from ``/Persons``.
        """
        return self.alias or self

    def __repr__(self):
        return f"Probe({self.file!r}, {self.method} {self.path})"


# The client's request surface (src/jellyfin/mod.rs, src/widgets.rs, src/sync/mod.rs).
WIDGET_FIELDS = (
    "PrimaryImageAspectRatio,DateCreated,Overview,PremiereDate,ProductionYear,RunTimeTicks,"
    "UserData,SeriesId,SeriesName,ParentIndexNumber,IndexNumber,MediaStreams,Genres,Studios,"
    "People,OfficialRating,CommunityRating,ProviderIds,Taglines,SortName"
)
SYNC_FIELDS_FULL = (
    "DateCreated,PremiereDate,CommunityRating,OfficialRating,Genres,Studios,People,Overview,"
    "ProviderIds,RunTimeTicks,UserData,PrimaryVersionId,ParentId,SeriesId,SeasonId,"
    "ParentIndexNumber,IndexNumber,ProductionYear,MediaStreams,MediaSourceCount,Taglines,"
    "OriginalTitle,Tags,ProductionLocations,RemoteTrailers,SortName,Status,ImageTags,"
    "BackdropImageTags,VoteCount"
)
DETAIL_FIELDS = (
    "DateCreated,PremiereDate,CommunityRating,OfficialRating,Genres,Studios,People,Overview,"
    "ProviderIds,RunTimeTicks,UserData,PrimaryVersionId,ParentId,SeriesId,SeasonId,"
    "ParentIndexNumber,IndexNumber,ProductionYear,MediaStreams,MediaSources,MediaSourceCount,"
    "Taglines,OriginalTitle,Tags,ProductionLocations,RemoteTrailers,SortName,Status,ImageTags,"
    "VoteCount"
)

ITEM_TYPES = ("Movie", "Series", "Season", "Episode", "BoxSet", "Person")

#: PlaybackInfo probe body: the client's flags minus UserId (user ids live in
#: request URLs only) and minus the device profile (a probe, not a playback).
PLAYBACK_PROBE_BODY = {
    "EnableDirectPlay": True,
    "EnableDirectStream": True,
    "EnableTranscoding": True,
    "AllowVideoStreamCopy": True,
    "AllowAudioStreamCopy": True,
    "AutoOpenLiveStream": False,
}

#: KodiSyncQueue delta probe.  The plugin scans its activity log from
#: ``LastUpdateDT``, so a fixed ancient watermark makes every capture scan the
#: whole library history and eventually exceed the request timeout. Fabricated
#: windows are tried most-recent first and merged per group until each group has
#: entries, which keeps the per-entry shape for every group (an all-empty delta
#: only carries the group arrays).
KODI_DELTA_FILE = "Jellyfin.Plugin.KodiSyncQueue-uid-GetItems"
KODI_DELTA_WINDOWS_DAYS = (30, 365)
KODI_DELTA_GROUPS = ("ItemsAdded", "ItemsUpdated", "UserDataChanged", "ItemsRemoved")


def kodi_delta_windows() -> list:
    """ISO watermarks for the delta probe, most recent first."""
    now = _dt.datetime.now(_dt.timezone.utc)
    return [
        (now - _dt.timedelta(days=days)).strftime("%Y-%m-%dT%H:%M:%S.0000000Z")
        for days in KODI_DELTA_WINDOWS_DAYS
    ]


def build_probes(ctx) -> list:
    """The endpoint inventory.  ``ctx`` supplies ids discovered at runtime;
    ids appear in request paths/queries only, never in output."""
    uid = ctx["uid"]
    probes = [
        Probe("System-Info-Public", "GET", "/System/Info/Public"),
    ]
    for item_type in ITEM_TYPES:
        query = [
            ("Recursive", "true"),
            ("IncludeItemTypes", item_type),
            ("StartIndex", "0"),
            ("Limit", "25"),
            ("Fields", SYNC_FIELDS_FULL),
            ("EnableTotalRecordCount", "true"),
        ]
        if item_type != "Person":
            # The client always excludes Person/Studio/Genre/LiveTvChannel; the
            # Person probe deliberately drops the exclusion to expose the
            # endpoint's per-type shape.
            query.append(("ExcludeItemTypes", "Person,Studio,Genre,LiveTvChannel"))
        alias = None
        if item_type == "Person":
            alias = Probe(
                "Users-uid-Items-Person", "GET", "/Persons",
                [("UserId", uid), ("Limit", "20"), ("Recursive", "true")],
            )
        probes.append(Probe(f"Users-uid-Items-{item_type}", "GET", f"/Users/{uid}/Items",
                            query, alias=alias))

    for item_id in (ctx["movies"][:3] + ctx["series"][:1] + ctx["seasons"][:1]
                    + ctx["episodes"][:3] + ctx["boxsets"][:1]):
        probes.append(Probe(
            "Users-uid-Items-id", "GET", f"/Users/{uid}/Items/{item_id}",
            [("Fields", DETAIL_FIELDS)],
        ))

    probes.append(Probe(
        "UserItems-Resume", "GET", "/UserItems/Resume",
        [("UserId", uid), ("Limit", "20"), ("Fields", WIDGET_FIELDS),
         ("MediaTypes", "Video"), ("EnableTotalRecordCount", "false")],
    ))
    probes.append(Probe(
        "Shows-NextUp", "GET", "/Shows/NextUp",
        [("UserId", uid), ("Limit", "20"), ("Fields", WIDGET_FIELDS),
         ("EnableResumable", "false"), ("EnableTotalRecordCount", "false")],
    ))
    for item_type in ("Movie", "Episode"):
        probes.append(Probe(
            f"Users-uid-Items-Latest-{item_type}", "GET", f"/Users/{uid}/Items/Latest",
            [("Limit", "20"), ("IncludeItemTypes", item_type),
             ("Fields", WIDGET_FIELDS), ("GroupItems", "false")],
        ))

    for item_id in (ctx["movies"][:1] + ctx["episodes"][:1]):
        probes.append(Probe(
            "Items-id-PlaybackInfo", "POST", f"/Items/{item_id}/PlaybackInfo",
            body=dict(PLAYBACK_PROBE_BODY),
        ))

    probes.append(Probe(
        "Persons", "GET", "/Persons",
        [("UserId", uid), ("Limit", "20"), ("Recursive", "true")],
    ))

    # One probe per the brief's discovery rule: "an episode with MediaSegments
    # if one exists" — so the real and the fake side sample the same semantic
    # class (a segmented episode) whenever both libraries have one.
    probes.append(Probe(
        "MediaSegments-id", "GET",
        f"/MediaSegments/{ctx['segmented_episode'] or ctx['episodes'][0]}",
    ))

    series_id = ctx["series"][0]
    probes.append(Probe(
        "Shows-seriesId-Episodes", "GET", f"/Shows/{series_id}/Episodes",
        [("UserId", uid), ("Limit", "20"), ("Fields", "Overview,ProviderIds,ImageTags")],
    ))
    probes.append(Probe(
        "Shows-seriesId-Episodes-AdjacentTo", "GET", f"/Shows/{series_id}/Episodes",
        [("UserId", uid), ("AdjacentTo", ctx["series_episode"]),
         ("IsMissing", "false"), ("IsVirtualUnaired", "false"),
         ("Fields", "Overview,ProviderIds,ImageTags")],
    ))

    probes.append(Probe(
        KODI_DELTA_FILE, "GET",
        f"/Jellyfin.Plugin.KodiSyncQueue/{uid}/GetItems",
        [("LastUpdateDT", kodi_delta_windows()[0])],
        prime_fake=True,
    ))
    return probes


# ------------------------------------------------------------- discovery

class CaptureError(RuntimeError):
    pass


def _origin(url: str) -> tuple[str, str, int]:
    parts = urllib.parse.urlsplit(url)
    scheme = parts.scheme.lower()
    port = parts.port
    if port is None:
        # An omitted port means the scheme default; `https://h` and
        # `https://h:443` are the same origin.
        port = {"http": 80, "https": 443}.get(scheme, 0)
    return (scheme, (parts.hostname or "").lower(), port)


class _SameOriginRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Follow redirects only while they stay on the Jellyfin origin.

    CPython copies the ``Authorization`` header onto a redirected request, so
    a cross-origin redirect would hand the API token to whatever host the
    redirect names.  Returning ``None`` refuses the redirect (urllib surfaces
    it as an ``HTTPError``); same-origin redirects behave exactly as before.
    """

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        if _origin(newurl) != _origin(req.full_url):
            return None
        return super().redirect_request(req, fp, code, msg, headers, newurl)


_OPENER = urllib.request.build_opener(_SameOriginRedirectHandler)


def request(base: str, token: str, probe: Probe):
    """Send one probe and return the parsed JSON.  Errors never include the
    URL (ids live in URLs) — only the endpoint file name and HTTP status."""
    url = base + probe.path
    if probe.query:
        url += "?" + urllib.parse.urlencode(probe.query)
    if urllib.parse.urlsplit(url).scheme not in ("http", "https"):
        raise CaptureError(f"{probe.file}: unsupported URL scheme")
    headers = {"Accept": "application/json"}
    if token:
        # Jellyfin 12 with EnableLegacyAuthorization=false: modern MediaBrowser
        # auth (X-Api-Key alone is rejected 401), same header form as the client.
        headers["Authorization"] = (
            f'MediaBrowser Client="e2e-shape-parity", Device="capture", '
            f'DeviceId="e2e-shape-parity", Version="1.0", Token="{token}"'
        )
    data = None
    if probe.body is not None:
        data = json.dumps(probe.body).encode("utf-8")
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=headers, method=probe.method)
    try:
        with _OPENER.open(req, timeout=60) as resp:
            return json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        raise CaptureError(f"{probe.file}: HTTP {exc.code}") from None
    except (urllib.error.URLError, TimeoutError, json.JSONDecodeError) as exc:
        raise CaptureError(f"{probe.file}: {type(exc).__name__}") from None


def kodi_delta(base: str, token: str, probe: Probe):
    """The KodiSyncQueue delta, merged from the narrowest windows that cover it.

    The response groups are independent — a recent window can carry added items
    without any user-data change — and the parity check needs every group's
    entry shape, so each window's groups are merged (empty arrays kept for their
    shape markers) and probing stops once all four have entries. A failed window
    is skipped, but incomplete coverage after a failure is an error: the missing
    groups cannot be certified, and returning a partial merge would silently drop
    them from the parity check. If no window yields any entries, the capture
    fails for the same reason.
    """
    windows = kodi_delta_windows()
    merged = {}
    last_error = None
    failures = 0
    for window in windows:
        candidate = Probe(probe.file, probe.method, probe.path, [("LastUpdateDT", window)])
        try:
            response = request(base, token, candidate)
        except CaptureError as exc:
            last_error = exc
            failures += 1
            continue
        if not isinstance(response, dict):
            continue
        for key, value in response.items():
            if key in KODI_DELTA_GROUPS:
                if isinstance(value, list):
                    merged.setdefault(key, []).extend(value)
            else:
                merged.setdefault(key, value)
        if all(merged.get(group) for group in KODI_DELTA_GROUPS):
            return merged
    if failures > 0:
        raise last_error from None
    if not any(merged.get(group) for group in KODI_DELTA_GROUPS):
        raise CaptureError(
            f"{probe.file}: empty delta for every window "
            f"({len(windows)} tried); capture cannot check the entry shape"
        )
    return merged


def discover(base: str, token: str, user_id: str | None = None) -> dict:
    """Runtime id discovery.  Ids stay inside request URLs; nothing here prints."""
    if user_id is None:
        try:
            users = request(base, token, Probe("_users", "GET", "/Users"))
        except CaptureError as exc:
            raise CaptureError(f"user discovery failed: {exc}") from None
        if not isinstance(users, list) or not users or not isinstance(users[0], dict) or not users[0].get("Id"):
            raise CaptureError("user discovery failed: no users returned")
        if len(users) > 1:
            print("note: multiple users exist; using the first (ids never shown)")
        user_id = str(users[0]["Id"])

    def ids_of(item_type: str, limit: int, start: int = 0) -> list:
        probe = Probe(
            "_discover", "GET", f"/Users/{user_id}/Items",
            [("Recursive", "true"), ("IncludeItemTypes", item_type), ("StartIndex", str(start)),
             ("Limit", str(limit)), ("Fields", "Id"), ("EnableTotalRecordCount", "false"),
             ("SortBy", "SortName"), ("SortOrder", "Ascending"),
             ("ExcludeItemTypes", "Person,Studio,Genre,LiveTvChannel")],
        )
        resp = request(base, token, probe)
        return [str(i["Id"]) for i in (resp.get("Items") or []) if isinstance(i, dict) and i.get("Id")]

    movies = ids_of("Movie", 3)
    series = ids_of("Series", 3)
    seasons = ids_of("Season", 3)
    episodes = ids_of("Episode", 6)
    boxsets = ids_of("BoxSet", 3)
    if not (movies and series and episodes):
        raise CaptureError("discovery failed: need at least one Movie, Series and Episode")

    series_episode = ""
    resp = request(base, token, Probe(
        "_discover", "GET", f"/Shows/{series[0]}/Episodes",
        [("UserId", user_id), ("Limit", "3"), ("Fields", "Id"),
         ("IsMissing", "false"), ("IsVirtualUnaired", "false")],
    ))
    for item in resp.get("Items") or []:
        if isinstance(item, dict) and item.get("Id"):
            series_episode = str(item["Id"])
            break
    if not series_episode:
        series_episode = episodes[0]

    # The discovery rule is "an episode with MediaSegments if one exists".
    # Jellyfin 12 exposes segments only per item (there is no segment field on
    # /Items and no list/filter endpoint), so a full scan costs one request per
    # episode — 14k+ on a real library. Scan a bounded, configurable sample and
    # record the outcome explicitly instead of silently falling back.
    try:
        scan_limit = max(1, int(os.environ.get("E2E_SEGMENT_SCAN_LIMIT", "50")))
    except ValueError:
        scan_limit = 50
    segmented_episode = ""
    scanned = 0
    start = 0
    page_size = min(50, scan_limit)
    while scanned < scan_limit:
        page = ids_of("Episode", page_size, start)
        if not page:
            break
        for ep in page:
            if scanned >= scan_limit:
                break
            scanned += 1
            probe = Probe("_discover", "GET", f"/MediaSegments/{ep}")
            resp = request(base, token, probe)
            items = resp if isinstance(resp, list) else (resp or {}).get("Items")
            if items:
                segmented_episode = ep
                break
        if segmented_episode:
            break
        start += len(page)
    # No silent fallback: say so, and let the probe target a known-unsegmented
    # episode (the fake models no segments), which the parity diff can still
    # compare field-for-field against the real capture's fallback.
    if not segmented_episode:
        print(
            f"note: scanned {scanned} episode(s) (limit {scan_limit}; "
            "set E2E_SEGMENT_SCAN_LIMIT to widen) without MediaSegments; "
            "Jellyfin has no segment list/filter, so a full scan is one request "
            "per episode. The MediaSegments probe uses an unsegmented episode.",
            file=sys.stderr,
        )

    return {
        "uid": user_id,
        "movies": movies,
        "series": series,
        "seasons": seasons,
        "episodes": episodes,
        "boxsets": boxsets,
        "series_episode": series_episode,
        "segmented_episode": segmented_episode,
        "segmented_episode_found": bool(segmented_episode),
    }


# ----------------------------------------------------------- leak guards

_ENTRY_RE = re.compile(
    r"^(?:[A-Za-z_][A-Za-z0-9_]*\[\]|<key>\[\]|\[\]|[A-Za-z_][A-Za-z0-9_]*|<key>)"
    r"(?:\.(?:[A-Za-z_][A-Za-z0-9_]*\[\]|<key>\[\]|\[\]|[A-Za-z_][A-Za-z0-9_]*|<key>))*"
    r":(?:str|int|float|bool|NoneType|array)$"
)
_UNSAFE_RE = re.compile(r"[^A-Za-z0-9_.\[\]:<>-]+")
_MIN_VALUE_LEN = 3
_MIN_SUBSTRING_LEN = 12
_MIN_SECRET_LEN = 4


def _redacted(entry: str, needles) -> str:
    """LEAK diagnostics: mask every denylist/secret occurrence in ``entry``.

    An assertion message must never echo the very value it caught, so hits are
    replaced by ``<redacted len=…>`` and any remaining non-schema characters
    collapse to ``<*>``.  What survives is the schema-ish path where the leak
    happened — enough to scrub the vector without re-leaking it.
    """
    out = entry
    for needle in sorted((n for n in needles if n), key=len, reverse=True):
        if needle in out:
            out = out.replace(needle, f"<redacted len={len(needle)}>")
    return _UNSAFE_RE.sub("<*>", out)


def collect_strings(value, out: set) -> set:
    """Every scalar value seen (the denylist's dynamic-data corpus).

    Dict keys are NOT collected here: a key is either a static field name
    (schema — never a denylist member) or a dynamic value-key, collected
    separately by :func:`collect_dynamic_keys`.
    """
    if isinstance(value, dict):
        for v in value.values():
            collect_strings(v, out)
    elif isinstance(value, list):
        for v in value:
            collect_strings(v, out)
    elif isinstance(value, str):
        out.add(value)
    elif isinstance(value, (int, float)) and not isinstance(value, bool):
        out.add(str(value))
    return out


def collect_dynamic_keys(value, id_values, out, prefix="") -> set:
    """Every dict key :func:`shape` rewrites to ``<key>`` (dynamic value-keys).

    Mirrors the collapse rule exactly (same :data:`DYNAMIC_MAPS` check, same
    :func:`is_dynamic_key` predicate), so the keys that reach the denylist are
    precisely the keys that cannot reach the output — data (uid / id / hash
    strings used as map keys), never a static field name.
    """
    if isinstance(value, dict):
        for k, v in value.items():
            last = prefix.rsplit(".", 1)[-1].removesuffix("[]")
            dynamic = last in DYNAMIC_MAPS or is_dynamic_key(k, id_values)
            if dynamic:
                out.add(str(k))
            collect_dynamic_keys(v, id_values, out, _cat(prefix, DYN if dynamic else k))
    elif isinstance(value, list):
        for v in value:
            collect_dynamic_keys(v, id_values, out, prefix)
    return out


def _segments(entry: str) -> list:
    path = entry.rsplit(":", 1)[0]
    return [seg.removesuffix("[]") for seg in path.split(".")]


def assert_no_leaks(files: dict, values: set, dyn_keys: set, secrets: set, schema_segments: set) -> None:
    """Assert no denylist entry survives into any output line.  Fails loudly.

    Two distinct corpora, following the collapse rule's dynamic-vs-static
    distinction:

    * ``values`` (scalar response values) drive the **value tiers** — their
      guarantee is unchanged: no VALUE may appear in output.  Long values
      (>= 12) must not appear as a substring; short values (3..11) must not
      appear as a whole path segment.  A value that coincides with a kept
      field name therefore aborts loudly (never silent blindness) unless it
      is schema vocabulary (the documented exemption below).
    * ``dyn_keys`` (dynamic value-keys — precisely the keys :func:`shape`
      rewrote to ``<key>``) and ``secrets`` drive the **key tier** (whole
      path segment at 3..11 chars, substring at >= 12).  Its needles are
      dynamic data and secrets ONLY — the collapse rule never rewrites a
      static field name, so a static field name can never trip this tier.

    Tiers (documented in the module docstring): grammar, secret substrings,
    value tiers (long-value substring >= 12; short-value whole-segment 3..11),
    and the key tier.  Denylist entries that occur as a **substring** of a
    schema vocabulary word (schema words, type names, the ``<key>``
    placeholder, ``[]``) are exempted first — equality included, proper
    substrings too (a value ``Play`` is exempt because it occurs inside the
    schema word ``Played``).  The exemption is deliberately broader than
    exact equality: a string carried inside a sanctioned schema word is
    indistinguishable from the schema at that scope (a ``LockedFields`` value
    ``CommunityRating`` is the field name ``CommunityRating``).
    """
    problems = []
    vocab = set(schema_segments) | set(TYPE_NAMES) | {DYN, "[]"}
    for seg in sorted(vocab):
        if seg != DYN and not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*|\[\]", seg):
            problems.append(f"schema vocabulary segment is not a field name: {_redacted(seg, set(values) | set(dyn_keys) | set(secrets))}")
    exempt = {v for v in set(values) | set(dyn_keys) if any(v in w for w in vocab)}
    value_nd = set(values) - exempt
    key_nd = (set(dyn_keys) | set(secrets)) - exempt
    needles = set(values) | set(dyn_keys) | set(secrets)
    for name in sorted(files):
        for entry in sorted(files[name]):
            if not _ENTRY_RE.match(entry):
                problems.append(f"{name}: bad grammar: {_redacted(entry, needles)}")
                continue
            for secret in sorted(secrets):
                if len(secret) >= _MIN_SECRET_LEN and secret in entry:
                    problems.append(f"{name}: secret material in line: {_redacted(entry, needles)}")
            for value in sorted(value_nd):
                if len(value) < _MIN_VALUE_LEN:
                    continue
                if len(value) >= _MIN_SUBSTRING_LEN:
                    if value in entry:
                        problems.append(f"{name}: value (len {len(value)}) appears in {_redacted(entry, needles)}")
                elif value in _segments(entry):
                    problems.append(f"{name}: value (len {len(value)}) used as key in {_redacted(entry, needles)}")
            for key in sorted(key_nd):
                if len(key) < _MIN_VALUE_LEN:
                    continue
                if len(key) >= _MIN_SUBSTRING_LEN:
                    if key in entry:
                        problems.append(f"{name}: dynamic key (len {len(key)}) appears in {_redacted(entry, needles)}")
                elif key in _segments(entry):
                    problems.append(f"{name}: dynamic key (len {len(key)}) used as key in {_redacted(entry, needles)}")
    if problems:
        for line in problems[:50]:
            print(f"LEAK: {line}", file=sys.stderr)
        raise SystemExit(f"leak assertion failed: {len(problems)} problem(s); nothing written")


def named(entries) -> set:
    """Schema-named entries — the comparable surface for parity diffs.

    Entries ending in a ``<key>`` placeholder (``ProviderIds.<key>:str``,
    ``ImageBlurHashes.<key>.<key>:str``) are excluded from parity diffs BY
    DESIGN: a ``<key>`` collapses many distinct dynamic keys into one token, so
    a terminal dynamic key is a structural marker, not a comparable field
    identifier.  The denylist and grammar assertions above govern them instead.

    A static field name beneath a collapsed key
    (``UserItemDataMap.<key>.Played:bool``) IS schema and stays comparable:
    real-only fields the fake does not model must still fail the strict
    ``missing = real - fake`` gate.  Under the collapse rule only demonstrably
    dynamic keys become ``<key>`` — a static field name is kept even when the
    same string appears as a value — so every field name survives into the
    comparable set (real-only fields the fake does not model included).
    """
    out = set()
    for e in entries:
        path = e.rsplit(":", 1)[0]
        segments = [seg.removesuffix("[]") for seg in path.split(".")]
        if DYN not in segments:
            out.add(e)
            continue
        first_dynamic = segments.index(DYN)
        if any(seg != DYN for seg in segments[first_dynamic + 1:]):
            out.add(e)
    return out


def diffable(entries) -> set:
    """Comparison view of named entries: int/float collapse to ``num``.

    JSON has a single number type; whether a value arrives as ``int`` or
    ``float`` is a lexical artifact (``8`` vs ``8.0``), not a shape difference.
    """
    out = set()
    for e in named(entries):
        if e.endswith(":int") or e.endswith(":float"):
            out.add(e.rsplit(":", 1)[0] + ":num")
        else:
            out.add(e)
    return out


# ------------------------------------------------------------------ main

def run_capture(out_dir: str) -> int:
    base = os.environ.get("JF_URL", "").rstrip("/")
    token = os.environ.get("JF_TOKEN", "")
    if not base or not token:
        raise SystemExit("JF_URL and JF_TOKEN are required in the environment")
    host = urllib.parse.urlsplit(base).hostname or ""
    if not host:
        raise SystemExit("JF_URL has no hostname")

    ctx = discover(base, token, os.environ.get("JF_USER_ID") or None)
    values: set = set()
    secrets = {token, host, ctx["uid"]}
    id_values = {token, ctx["uid"]}
    schema_segments: set = {
        seg.removesuffix("[]") or "[]"
        for paths in SCHEMA.values()
        for path in paths
        for seg in path.split(".")
    }
    responses = collect_responses(base, token, ctx, for_fake=False)
    for _, resp in responses:
        collect_strings(resp, values)
    dyn_keys: set = set()
    for _, resp in responses:
        collect_dynamic_keys(resp, id_values, dyn_keys)
    files: dict = {}
    for name, resp in responses:
        files.setdefault(name, set()).update(shape(resp, id_values=id_values))

    assert_no_leaks(files, values, dyn_keys, secrets, schema_segments)

    os.makedirs(out_dir, exist_ok=True)
    for name in sorted(files):
        path = os.path.join(out_dir, f"{name}.json")
        with open(path, "w", encoding="utf-8") as fh:
            json.dump(sorted(files[name]), fh, indent=1)
            fh.write("\n")
        # Post-write re-read: verify the file exactly as serialized (defends
        # against any write-path slip), then report only counts — never names.
        with open(path, encoding="utf-8") as fh:
            written = set(json.loads(fh.read()))
        assert_no_leaks({name: written}, values, dyn_keys, secrets, schema_segments)
        scrubbed = sum(1 for e in written if DYN in e)
        print(f"wrote {name}.json ({len(written)} entries, {scrubbed} scrubbed)")
    return 0


SCHEMA: dict = {
    # Generated by `python3 e2e/parity/capture_shapes.py --emit-schema` from the
    # fake's own responses.  Reference vocabulary ONLY (the leak guard's
    # schema-word set) — never a capture filter: field-name paths are the
    # sanctioned output and the dynamic-key rule in shape() is what governs
    # keys.  Static key-paths only — schema field names, never values.
    # Regenerate after fake changes.
    'Items-id-PlaybackInfo': frozenset((
        'MediaSources',
        'MediaSources[]',
        'MediaSources[].Bitrate',
        'MediaSources[].Container',
        'MediaSources[].DefaultAudioStreamIndex',
        'MediaSources[].DefaultSubtitleStreamIndex',
        'MediaSources[].DirectStreamUrl',
        'MediaSources[].ETag',
        'MediaSources[].Formats',
        'MediaSources[].Formats[]',
        'MediaSources[].GenPtsInput',
        'MediaSources[].HasSegments',
        'MediaSources[].Id',
        'MediaSources[].IgnoreDts',
        'MediaSources[].IgnoreIndex',
        'MediaSources[].IsInfiniteStream',
        'MediaSources[].IsRemote',
        'MediaSources[].MediaAttachments',
        'MediaSources[].MediaAttachments[]',
        'MediaSources[].MediaStreams',
        'MediaSources[].MediaStreams[]',
        'MediaSources[].MediaStreams[].AspectRatio',
        'MediaSources[].MediaStreams[].AudioSpatialFormat',
        'MediaSources[].MediaStreams[].AverageFrameRate',
        'MediaSources[].MediaStreams[].BitDepth',
        'MediaSources[].MediaStreams[].BitRate',
        'MediaSources[].MediaStreams[].ChannelLayout',
        'MediaSources[].MediaStreams[].Channels',
        'MediaSources[].MediaStreams[].Codec',
        'MediaSources[].MediaStreams[].CodecTag',
        'MediaSources[].MediaStreams[].ColorPrimaries',
        'MediaSources[].MediaStreams[].ColorSpace',
        'MediaSources[].MediaStreams[].ColorTransfer',
        'MediaSources[].MediaStreams[].Comment',
        'MediaSources[].MediaStreams[].DisplayTitle',
        'MediaSources[].MediaStreams[].Height',
        'MediaSources[].MediaStreams[].Index',
        'MediaSources[].MediaStreams[].IsAVC',
        'MediaSources[].MediaStreams[].IsAnamorphic',
        'MediaSources[].MediaStreams[].IsDefault',
        'MediaSources[].MediaStreams[].IsExternal',
        'MediaSources[].MediaStreams[].IsForced',
        'MediaSources[].MediaStreams[].IsHearingImpaired',
        'MediaSources[].MediaStreams[].IsInterlaced',
        'MediaSources[].MediaStreams[].IsOriginal',
        'MediaSources[].MediaStreams[].IsTextSubtitleStream',
        'MediaSources[].MediaStreams[].Language',
        'MediaSources[].MediaStreams[].Level',
        'MediaSources[].MediaStreams[].LocalizedDefault',
        'MediaSources[].MediaStreams[].LocalizedExternal',
        'MediaSources[].MediaStreams[].LocalizedForced',
        'MediaSources[].MediaStreams[].LocalizedHearingImpaired',
        'MediaSources[].MediaStreams[].LocalizedLanguage',
        'MediaSources[].MediaStreams[].LocalizedOriginal',
        'MediaSources[].MediaStreams[].LocalizedUndefined',
        'MediaSources[].MediaStreams[].NalLengthSize',
        'MediaSources[].MediaStreams[].PixelFormat',
        'MediaSources[].MediaStreams[].Profile',
        'MediaSources[].MediaStreams[].RealFrameRate',
        'MediaSources[].MediaStreams[].RefFrames',
        'MediaSources[].MediaStreams[].ReferenceFrameRate',
        'MediaSources[].MediaStreams[].SampleRate',
        'MediaSources[].MediaStreams[].Score',
        'MediaSources[].MediaStreams[].SupportsExternalStream',
        'MediaSources[].MediaStreams[].TimeBase',
        'MediaSources[].MediaStreams[].Title',
        'MediaSources[].MediaStreams[].Type',
        'MediaSources[].MediaStreams[].VideoRange',
        'MediaSources[].MediaStreams[].VideoRangeType',
        'MediaSources[].MediaStreams[].Width',
        'MediaSources[].Name',
        'MediaSources[].Path',
        'MediaSources[].Protocol',
        'MediaSources[].ReadAtNativeFramerate',
        'MediaSources[].RequiresClosing',
        'MediaSources[].RequiresLooping',
        'MediaSources[].RequiresOpening',
        'MediaSources[].RunTimeTicks',
        'MediaSources[].Size',
        'MediaSources[].SupportsDirectPlay',
        'MediaSources[].SupportsDirectStream',
        'MediaSources[].SupportsProbing',
        'MediaSources[].SupportsTranscoding',
        'MediaSources[].TranscodingSubProtocol',
        'MediaSources[].TranscodingUrl',
        'MediaSources[].Type',
        'MediaSources[].UseMostCompatibleTranscodingProfile',
        'MediaSources[].VideoType',
        'PlaySessionId',
    )),
    'Jellyfin.Plugin.KodiSyncQueue-uid-GetItems': frozenset((
        'ItemsAdded',
        'ItemsAdded[]',
        'ItemsRemoved',
        'ItemsRemoved[]',
        'ItemsUpdated',
        'ItemsUpdated[]',
        'UserDataChanged',
        'UserDataChanged[]',
        'UserDataChanged[].IsFavorite',
        'UserDataChanged[].ItemId',
        'UserDataChanged[].Key',
        'UserDataChanged[].LastPlayedDate',
        'UserDataChanged[].PlayCount',
        'UserDataChanged[].PlaybackPositionTicks',
        'UserDataChanged[].Played',
        'UserDataChanged[].PlayedPercentage',
        'UserDataChanged[].UnplayedItemCount',
    )),
    'MediaSegments-id': frozenset((
        'Items',
        'Items[]',
        'Items[].EndTicks',
        'Items[].Id',
        'Items[].ItemId',
        'Items[].StartTicks',
        'Items[].Type',
        'StartIndex',
        'TotalRecordCount',
    )),
    'Persons': frozenset((
        'Items',
        'Items[]',
        'Items[].BackdropImageTags',
        'Items[].BackdropImageTags[]',
        'Items[].CanDelete',
        'Items[].CanDownload',
        'Items[].ChannelId',
        'Items[].DateCreated',
        'Items[].DateModified',
        'Items[].DisplayPreferencesId',
        'Items[].EnableMediaSourceDisplay',
        'Items[].EndDate',
        'Items[].Etag',
        'Items[].GenreItems',
        'Items[].GenreItems[]',
        'Items[].Genres',
        'Items[].Genres[]',
        'Items[].Id',
        'Items[].ImageTags',
        'Items[].IsFolder',
        'Items[].LocationType',
        'Items[].LockData',
        'Items[].LockedFields',
        'Items[].LockedFields[]',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].Overview',
        'Items[].ParentId',
        'Items[].People',
        'Items[].People[]',
        'Items[].PlayAccess',
        'Items[].PremiereDate',
        'Items[].PrimaryImageAspectRatio',
        'Items[].ProductionLocations',
        'Items[].ProductionLocations[]',
        'Items[].RemoteTrailers',
        'Items[].RemoteTrailers[]',
        'Items[].ServerId',
        'Items[].SortName',
        'Items[].Studios',
        'Items[].Studios[]',
        'Items[].Taglines',
        'Items[].Taglines[]',
        'Items[].Tags',
        'Items[].Tags[]',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.ItemId',
        'Items[].UserData.Key',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
        'Items[].UserData.PlayedPercentage',
        'Items[].UserData.UnplayedItemCount',
        'StartIndex',
        'TotalRecordCount',
    )),
    'Shows-NextUp': frozenset((
        'Items',
        'Items[]',
        'Items[].BackdropImageTags',
        'Items[].BackdropImageTags[]',
        'Items[].CanDelete',
        'Items[].CanDownload',
        'Items[].ChannelId',
        'Items[].CommunityRating',
        'Items[].Container',
        'Items[].DateCreated',
        'Items[].DateModified',
        'Items[].DisplayPreferencesId',
        'Items[].EnableMediaSourceDisplay',
        'Items[].Etag',
        'Items[].GenreItems',
        'Items[].GenreItems[]',
        'Items[].GenreItems[].Id',
        'Items[].GenreItems[].Name',
        'Items[].Genres',
        'Items[].Genres[]',
        'Items[].HasSubtitles',
        'Items[].Id',
        'Items[].IndexNumber',
        'Items[].IndexNumberEnd',
        'Items[].IsFolder',
        'Items[].LocationType',
        'Items[].LockData',
        'Items[].LockedFields',
        'Items[].LockedFields[]',
        'Items[].MediaSourceCount',
        'Items[].MediaSources',
        'Items[].MediaSources[]',
        'Items[].MediaSources[].Bitrate',
        'Items[].MediaSources[].Container',
        'Items[].MediaSources[].DefaultAudioStreamIndex',
        'Items[].MediaSources[].DefaultSubtitleStreamIndex',
        'Items[].MediaSources[].DirectStreamUrl',
        'Items[].MediaSources[].ETag',
        'Items[].MediaSources[].Formats',
        'Items[].MediaSources[].Formats[]',
        'Items[].MediaSources[].GenPtsInput',
        'Items[].MediaSources[].HasSegments',
        'Items[].MediaSources[].Id',
        'Items[].MediaSources[].IgnoreDts',
        'Items[].MediaSources[].IgnoreIndex',
        'Items[].MediaSources[].IsInfiniteStream',
        'Items[].MediaSources[].IsRemote',
        'Items[].MediaSources[].MediaAttachments',
        'Items[].MediaSources[].MediaAttachments[]',
        'Items[].MediaSources[].MediaStreams',
        'Items[].MediaSources[].MediaStreams[]',
        'Items[].MediaSources[].MediaStreams[].AspectRatio',
        'Items[].MediaSources[].MediaStreams[].AudioSpatialFormat',
        'Items[].MediaSources[].MediaStreams[].AverageFrameRate',
        'Items[].MediaSources[].MediaStreams[].BitDepth',
        'Items[].MediaSources[].MediaStreams[].BitRate',
        'Items[].MediaSources[].MediaStreams[].ChannelLayout',
        'Items[].MediaSources[].MediaStreams[].Channels',
        'Items[].MediaSources[].MediaStreams[].Codec',
        'Items[].MediaSources[].MediaStreams[].CodecTag',
        'Items[].MediaSources[].MediaStreams[].ColorPrimaries',
        'Items[].MediaSources[].MediaStreams[].ColorSpace',
        'Items[].MediaSources[].MediaStreams[].ColorTransfer',
        'Items[].MediaSources[].MediaStreams[].Comment',
        'Items[].MediaSources[].MediaStreams[].DisplayTitle',
        'Items[].MediaSources[].MediaStreams[].Height',
        'Items[].MediaSources[].MediaStreams[].Index',
        'Items[].MediaSources[].MediaStreams[].IsAVC',
        'Items[].MediaSources[].MediaStreams[].IsAnamorphic',
        'Items[].MediaSources[].MediaStreams[].IsDefault',
        'Items[].MediaSources[].MediaStreams[].IsExternal',
        'Items[].MediaSources[].MediaStreams[].IsForced',
        'Items[].MediaSources[].MediaStreams[].IsHearingImpaired',
        'Items[].MediaSources[].MediaStreams[].IsInterlaced',
        'Items[].MediaSources[].MediaStreams[].IsOriginal',
        'Items[].MediaSources[].MediaStreams[].IsTextSubtitleStream',
        'Items[].MediaSources[].MediaStreams[].Language',
        'Items[].MediaSources[].MediaStreams[].Level',
        'Items[].MediaSources[].MediaStreams[].LocalizedDefault',
        'Items[].MediaSources[].MediaStreams[].LocalizedExternal',
        'Items[].MediaSources[].MediaStreams[].LocalizedForced',
        'Items[].MediaSources[].MediaStreams[].LocalizedHearingImpaired',
        'Items[].MediaSources[].MediaStreams[].LocalizedLanguage',
        'Items[].MediaSources[].MediaStreams[].LocalizedOriginal',
        'Items[].MediaSources[].MediaStreams[].LocalizedUndefined',
        'Items[].MediaSources[].MediaStreams[].NalLengthSize',
        'Items[].MediaSources[].MediaStreams[].PixelFormat',
        'Items[].MediaSources[].MediaStreams[].Profile',
        'Items[].MediaSources[].MediaStreams[].RealFrameRate',
        'Items[].MediaSources[].MediaStreams[].RefFrames',
        'Items[].MediaSources[].MediaStreams[].ReferenceFrameRate',
        'Items[].MediaSources[].MediaStreams[].SampleRate',
        'Items[].MediaSources[].MediaStreams[].Score',
        'Items[].MediaSources[].MediaStreams[].SupportsExternalStream',
        'Items[].MediaSources[].MediaStreams[].TimeBase',
        'Items[].MediaSources[].MediaStreams[].Title',
        'Items[].MediaSources[].MediaStreams[].Type',
        'Items[].MediaSources[].MediaStreams[].VideoRange',
        'Items[].MediaSources[].MediaStreams[].VideoRangeType',
        'Items[].MediaSources[].MediaStreams[].Width',
        'Items[].MediaSources[].Name',
        'Items[].MediaSources[].Path',
        'Items[].MediaSources[].Protocol',
        'Items[].MediaSources[].ReadAtNativeFramerate',
        'Items[].MediaSources[].RequiresClosing',
        'Items[].MediaSources[].RequiresLooping',
        'Items[].MediaSources[].RequiresOpening',
        'Items[].MediaSources[].RunTimeTicks',
        'Items[].MediaSources[].Size',
        'Items[].MediaSources[].SupportsDirectPlay',
        'Items[].MediaSources[].SupportsDirectStream',
        'Items[].MediaSources[].SupportsProbing',
        'Items[].MediaSources[].SupportsTranscoding',
        'Items[].MediaSources[].TranscodingSubProtocol',
        'Items[].MediaSources[].TranscodingUrl',
        'Items[].MediaSources[].Type',
        'Items[].MediaSources[].UseMostCompatibleTranscodingProfile',
        'Items[].MediaSources[].VideoType',
        'Items[].MediaStreams',
        'Items[].MediaStreams[]',
        'Items[].MediaStreams[].AspectRatio',
        'Items[].MediaStreams[].AudioSpatialFormat',
        'Items[].MediaStreams[].AverageFrameRate',
        'Items[].MediaStreams[].BitDepth',
        'Items[].MediaStreams[].BitRate',
        'Items[].MediaStreams[].ChannelLayout',
        'Items[].MediaStreams[].Channels',
        'Items[].MediaStreams[].Codec',
        'Items[].MediaStreams[].CodecTag',
        'Items[].MediaStreams[].ColorPrimaries',
        'Items[].MediaStreams[].ColorSpace',
        'Items[].MediaStreams[].ColorTransfer',
        'Items[].MediaStreams[].Comment',
        'Items[].MediaStreams[].DisplayTitle',
        'Items[].MediaStreams[].Height',
        'Items[].MediaStreams[].Index',
        'Items[].MediaStreams[].IsAVC',
        'Items[].MediaStreams[].IsAnamorphic',
        'Items[].MediaStreams[].IsDefault',
        'Items[].MediaStreams[].IsExternal',
        'Items[].MediaStreams[].IsForced',
        'Items[].MediaStreams[].IsHearingImpaired',
        'Items[].MediaStreams[].IsInterlaced',
        'Items[].MediaStreams[].IsOriginal',
        'Items[].MediaStreams[].IsTextSubtitleStream',
        'Items[].MediaStreams[].Language',
        'Items[].MediaStreams[].Level',
        'Items[].MediaStreams[].LocalizedDefault',
        'Items[].MediaStreams[].LocalizedExternal',
        'Items[].MediaStreams[].LocalizedForced',
        'Items[].MediaStreams[].LocalizedHearingImpaired',
        'Items[].MediaStreams[].LocalizedLanguage',
        'Items[].MediaStreams[].LocalizedOriginal',
        'Items[].MediaStreams[].LocalizedUndefined',
        'Items[].MediaStreams[].NalLengthSize',
        'Items[].MediaStreams[].PixelFormat',
        'Items[].MediaStreams[].Profile',
        'Items[].MediaStreams[].RealFrameRate',
        'Items[].MediaStreams[].RefFrames',
        'Items[].MediaStreams[].ReferenceFrameRate',
        'Items[].MediaStreams[].SampleRate',
        'Items[].MediaStreams[].Score',
        'Items[].MediaStreams[].SupportsExternalStream',
        'Items[].MediaStreams[].TimeBase',
        'Items[].MediaStreams[].Title',
        'Items[].MediaStreams[].Type',
        'Items[].MediaStreams[].VideoRange',
        'Items[].MediaStreams[].VideoRangeType',
        'Items[].MediaStreams[].Width',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].OriginalTitle',
        'Items[].Overview',
        'Items[].ParentBackdropImageTags',
        'Items[].ParentBackdropImageTags[]',
        'Items[].ParentBackdropItemId',
        'Items[].ParentId',
        'Items[].ParentIndexNumber',
        'Items[].ParentLogoImageTag',
        'Items[].ParentLogoItemId',
        'Items[].ParentPrimaryImageItemId',
        'Items[].ParentPrimaryImageTag',
        'Items[].ParentThumbImageTag',
        'Items[].ParentThumbItemId',
        'Items[].Path',
        'Items[].People',
        'Items[].People[]',
        'Items[].People[].Id',
        'Items[].People[].Name',
        'Items[].People[].PrimaryImageTag',
        'Items[].People[].Role',
        'Items[].People[].Type',
        'Items[].PlayAccess',
        'Items[].PremiereDate',
        'Items[].PrimaryImageAspectRatio',
        'Items[].ProductionYear',
        'Items[].RemoteTrailers',
        'Items[].RemoteTrailers[]',
        'Items[].RemoteTrailers[].Name',
        'Items[].RemoteTrailers[].Url',
        'Items[].RunTimeTicks',
        'Items[].SeasonId',
        'Items[].SeasonName',
        'Items[].SeriesId',
        'Items[].SeriesName',
        'Items[].SeriesPrimaryImageTag',
        'Items[].SeriesStudio',
        'Items[].ServerId',
        'Items[].SortName',
        'Items[].Studios',
        'Items[].Studios[]',
        'Items[].Taglines',
        'Items[].Taglines[]',
        'Items[].Tags',
        'Items[].Tags[]',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.ItemId',
        'Items[].UserData.Key',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
        'Items[].UserData.PlayedPercentage',
        'Items[].UserData.UnplayedItemCount',
        'Items[].VideoType',
        'StartIndex',
        'TotalRecordCount',
    )),
    'Shows-seriesId-Episodes': frozenset((
        'Items',
        'Items[]',
        'Items[].BackdropImageTags',
        'Items[].BackdropImageTags[]',
        'Items[].CanDelete',
        'Items[].CanDownload',
        'Items[].ChannelId',
        'Items[].CommunityRating',
        'Items[].Container',
        'Items[].DateCreated',
        'Items[].DateModified',
        'Items[].DisplayPreferencesId',
        'Items[].EnableMediaSourceDisplay',
        'Items[].Etag',
        'Items[].GenreItems',
        'Items[].GenreItems[]',
        'Items[].GenreItems[].Id',
        'Items[].GenreItems[].Name',
        'Items[].Genres',
        'Items[].Genres[]',
        'Items[].HasSubtitles',
        'Items[].Id',
        'Items[].ImageTags',
        'Items[].IndexNumber',
        'Items[].IndexNumberEnd',
        'Items[].IsFolder',
        'Items[].IsMissing',
        'Items[].IsVirtualUnaired',
        'Items[].LocationType',
        'Items[].LockData',
        'Items[].LockedFields',
        'Items[].LockedFields[]',
        'Items[].MediaSegments',
        'Items[].MediaSegments[]',
        'Items[].MediaSegments[].EndTicks',
        'Items[].MediaSegments[].Id',
        'Items[].MediaSegments[].ItemId',
        'Items[].MediaSegments[].StartTicks',
        'Items[].MediaSegments[].Type',
        'Items[].MediaSourceCount',
        'Items[].MediaSources',
        'Items[].MediaSources[]',
        'Items[].MediaSources[].Bitrate',
        'Items[].MediaSources[].Container',
        'Items[].MediaSources[].DefaultAudioStreamIndex',
        'Items[].MediaSources[].DefaultSubtitleStreamIndex',
        'Items[].MediaSources[].DirectStreamUrl',
        'Items[].MediaSources[].ETag',
        'Items[].MediaSources[].Formats',
        'Items[].MediaSources[].Formats[]',
        'Items[].MediaSources[].GenPtsInput',
        'Items[].MediaSources[].HasSegments',
        'Items[].MediaSources[].Id',
        'Items[].MediaSources[].IgnoreDts',
        'Items[].MediaSources[].IgnoreIndex',
        'Items[].MediaSources[].IsInfiniteStream',
        'Items[].MediaSources[].IsRemote',
        'Items[].MediaSources[].MediaAttachments',
        'Items[].MediaSources[].MediaAttachments[]',
        'Items[].MediaSources[].MediaStreams',
        'Items[].MediaSources[].MediaStreams[]',
        'Items[].MediaSources[].MediaStreams[].AspectRatio',
        'Items[].MediaSources[].MediaStreams[].AudioSpatialFormat',
        'Items[].MediaSources[].MediaStreams[].AverageFrameRate',
        'Items[].MediaSources[].MediaStreams[].BitDepth',
        'Items[].MediaSources[].MediaStreams[].BitRate',
        'Items[].MediaSources[].MediaStreams[].BlPresentFlag',
        'Items[].MediaSources[].MediaStreams[].ChannelLayout',
        'Items[].MediaSources[].MediaStreams[].Channels',
        'Items[].MediaSources[].MediaStreams[].Codec',
        'Items[].MediaSources[].MediaStreams[].CodecTag',
        'Items[].MediaSources[].MediaStreams[].ColorPrimaries',
        'Items[].MediaSources[].MediaStreams[].ColorSpace',
        'Items[].MediaSources[].MediaStreams[].ColorTransfer',
        'Items[].MediaSources[].MediaStreams[].Comment',
        'Items[].MediaSources[].MediaStreams[].DisplayTitle',
        'Items[].MediaSources[].MediaStreams[].DvBlSignalCompatibilityId',
        'Items[].MediaSources[].MediaStreams[].DvLevel',
        'Items[].MediaSources[].MediaStreams[].DvProfile',
        'Items[].MediaSources[].MediaStreams[].DvVersionMajor',
        'Items[].MediaSources[].MediaStreams[].DvVersionMinor',
        'Items[].MediaSources[].MediaStreams[].ElPresentFlag',
        'Items[].MediaSources[].MediaStreams[].Hdr10PlusPresentFlag',
        'Items[].MediaSources[].MediaStreams[].Height',
        'Items[].MediaSources[].MediaStreams[].Index',
        'Items[].MediaSources[].MediaStreams[].IsAVC',
        'Items[].MediaSources[].MediaStreams[].IsAnamorphic',
        'Items[].MediaSources[].MediaStreams[].IsDefault',
        'Items[].MediaSources[].MediaStreams[].IsExternal',
        'Items[].MediaSources[].MediaStreams[].IsForced',
        'Items[].MediaSources[].MediaStreams[].IsHearingImpaired',
        'Items[].MediaSources[].MediaStreams[].IsInterlaced',
        'Items[].MediaSources[].MediaStreams[].IsOriginal',
        'Items[].MediaSources[].MediaStreams[].IsTextSubtitleStream',
        'Items[].MediaSources[].MediaStreams[].Language',
        'Items[].MediaSources[].MediaStreams[].Level',
        'Items[].MediaSources[].MediaStreams[].LocalizedDefault',
        'Items[].MediaSources[].MediaStreams[].LocalizedExternal',
        'Items[].MediaSources[].MediaStreams[].LocalizedForced',
        'Items[].MediaSources[].MediaStreams[].LocalizedHearingImpaired',
        'Items[].MediaSources[].MediaStreams[].LocalizedLanguage',
        'Items[].MediaSources[].MediaStreams[].LocalizedOriginal',
        'Items[].MediaSources[].MediaStreams[].LocalizedUndefined',
        'Items[].MediaSources[].MediaStreams[].NalLengthSize',
        'Items[].MediaSources[].MediaStreams[].PixelFormat',
        'Items[].MediaSources[].MediaStreams[].Profile',
        'Items[].MediaSources[].MediaStreams[].RealFrameRate',
        'Items[].MediaSources[].MediaStreams[].RefFrames',
        'Items[].MediaSources[].MediaStreams[].ReferenceFrameRate',
        'Items[].MediaSources[].MediaStreams[].RpuPresentFlag',
        'Items[].MediaSources[].MediaStreams[].SampleRate',
        'Items[].MediaSources[].MediaStreams[].Score',
        'Items[].MediaSources[].MediaStreams[].SupportsExternalStream',
        'Items[].MediaSources[].MediaStreams[].TimeBase',
        'Items[].MediaSources[].MediaStreams[].Title',
        'Items[].MediaSources[].MediaStreams[].Type',
        'Items[].MediaSources[].MediaStreams[].VideoDoViTitle',
        'Items[].MediaSources[].MediaStreams[].VideoRange',
        'Items[].MediaSources[].MediaStreams[].VideoRangeType',
        'Items[].MediaSources[].MediaStreams[].Width',
        'Items[].MediaSources[].Name',
        'Items[].MediaSources[].Path',
        'Items[].MediaSources[].Protocol',
        'Items[].MediaSources[].ReadAtNativeFramerate',
        'Items[].MediaSources[].RequiresClosing',
        'Items[].MediaSources[].RequiresLooping',
        'Items[].MediaSources[].RequiresOpening',
        'Items[].MediaSources[].RunTimeTicks',
        'Items[].MediaSources[].Size',
        'Items[].MediaSources[].SupportsDirectPlay',
        'Items[].MediaSources[].SupportsDirectStream',
        'Items[].MediaSources[].SupportsProbing',
        'Items[].MediaSources[].SupportsTranscoding',
        'Items[].MediaSources[].TranscodingSubProtocol',
        'Items[].MediaSources[].TranscodingUrl',
        'Items[].MediaSources[].Type',
        'Items[].MediaSources[].UseMostCompatibleTranscodingProfile',
        'Items[].MediaSources[].VideoType',
        'Items[].MediaStreams',
        'Items[].MediaStreams[]',
        'Items[].MediaStreams[].AspectRatio',
        'Items[].MediaStreams[].AudioSpatialFormat',
        'Items[].MediaStreams[].AverageFrameRate',
        'Items[].MediaStreams[].BitDepth',
        'Items[].MediaStreams[].BitRate',
        'Items[].MediaStreams[].BlPresentFlag',
        'Items[].MediaStreams[].ChannelLayout',
        'Items[].MediaStreams[].Channels',
        'Items[].MediaStreams[].Codec',
        'Items[].MediaStreams[].CodecTag',
        'Items[].MediaStreams[].ColorPrimaries',
        'Items[].MediaStreams[].ColorSpace',
        'Items[].MediaStreams[].ColorTransfer',
        'Items[].MediaStreams[].Comment',
        'Items[].MediaStreams[].DisplayTitle',
        'Items[].MediaStreams[].DvBlSignalCompatibilityId',
        'Items[].MediaStreams[].DvLevel',
        'Items[].MediaStreams[].DvProfile',
        'Items[].MediaStreams[].DvVersionMajor',
        'Items[].MediaStreams[].DvVersionMinor',
        'Items[].MediaStreams[].ElPresentFlag',
        'Items[].MediaStreams[].Hdr10PlusPresentFlag',
        'Items[].MediaStreams[].Height',
        'Items[].MediaStreams[].Index',
        'Items[].MediaStreams[].IsAVC',
        'Items[].MediaStreams[].IsAnamorphic',
        'Items[].MediaStreams[].IsDefault',
        'Items[].MediaStreams[].IsExternal',
        'Items[].MediaStreams[].IsForced',
        'Items[].MediaStreams[].IsHearingImpaired',
        'Items[].MediaStreams[].IsInterlaced',
        'Items[].MediaStreams[].IsOriginal',
        'Items[].MediaStreams[].IsTextSubtitleStream',
        'Items[].MediaStreams[].Language',
        'Items[].MediaStreams[].Level',
        'Items[].MediaStreams[].LocalizedDefault',
        'Items[].MediaStreams[].LocalizedExternal',
        'Items[].MediaStreams[].LocalizedForced',
        'Items[].MediaStreams[].LocalizedHearingImpaired',
        'Items[].MediaStreams[].LocalizedLanguage',
        'Items[].MediaStreams[].LocalizedOriginal',
        'Items[].MediaStreams[].LocalizedUndefined',
        'Items[].MediaStreams[].NalLengthSize',
        'Items[].MediaStreams[].PixelFormat',
        'Items[].MediaStreams[].Profile',
        'Items[].MediaStreams[].RealFrameRate',
        'Items[].MediaStreams[].RefFrames',
        'Items[].MediaStreams[].ReferenceFrameRate',
        'Items[].MediaStreams[].RpuPresentFlag',
        'Items[].MediaStreams[].SampleRate',
        'Items[].MediaStreams[].Score',
        'Items[].MediaStreams[].SupportsExternalStream',
        'Items[].MediaStreams[].TimeBase',
        'Items[].MediaStreams[].Title',
        'Items[].MediaStreams[].Type',
        'Items[].MediaStreams[].VideoDoViTitle',
        'Items[].MediaStreams[].VideoRange',
        'Items[].MediaStreams[].VideoRangeType',
        'Items[].MediaStreams[].Width',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].OriginalTitle',
        'Items[].Overview',
        'Items[].ParentBackdropImageTags',
        'Items[].ParentBackdropImageTags[]',
        'Items[].ParentBackdropItemId',
        'Items[].ParentId',
        'Items[].ParentIndexNumber',
        'Items[].ParentLogoImageTag',
        'Items[].ParentLogoItemId',
        'Items[].ParentPrimaryImageItemId',
        'Items[].ParentPrimaryImageTag',
        'Items[].ParentThumbImageTag',
        'Items[].ParentThumbItemId',
        'Items[].Path',
        'Items[].People',
        'Items[].People[]',
        'Items[].People[].Id',
        'Items[].People[].Name',
        'Items[].People[].PrimaryImageTag',
        'Items[].People[].Role',
        'Items[].People[].Type',
        'Items[].PlayAccess',
        'Items[].PremiereDate',
        'Items[].PrimaryImageAspectRatio',
        'Items[].ProductionYear',
        'Items[].RemoteTrailers',
        'Items[].RemoteTrailers[]',
        'Items[].RemoteTrailers[].Name',
        'Items[].RemoteTrailers[].Url',
        'Items[].RunTimeTicks',
        'Items[].SeasonId',
        'Items[].SeasonName',
        'Items[].SeriesId',
        'Items[].SeriesName',
        'Items[].SeriesPrimaryImageTag',
        'Items[].SeriesStudio',
        'Items[].ServerId',
        'Items[].SortName',
        'Items[].Studios',
        'Items[].Studios[]',
        'Items[].Taglines',
        'Items[].Taglines[]',
        'Items[].Tags',
        'Items[].Tags[]',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.ItemId',
        'Items[].UserData.Key',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
        'Items[].UserData.PlayedPercentage',
        'Items[].UserData.UnplayedItemCount',
        'Items[].VideoType',
        'StartIndex',
        'TotalRecordCount',
    )),
    'Shows-seriesId-Episodes-AdjacentTo': frozenset((
        'Items',
        'Items[]',
        'Items[].BackdropImageTags',
        'Items[].BackdropImageTags[]',
        'Items[].CanDelete',
        'Items[].CanDownload',
        'Items[].ChannelId',
        'Items[].CommunityRating',
        'Items[].Container',
        'Items[].DateCreated',
        'Items[].DateModified',
        'Items[].DisplayPreferencesId',
        'Items[].EnableMediaSourceDisplay',
        'Items[].Etag',
        'Items[].GenreItems',
        'Items[].GenreItems[]',
        'Items[].GenreItems[].Id',
        'Items[].GenreItems[].Name',
        'Items[].Genres',
        'Items[].Genres[]',
        'Items[].HasSubtitles',
        'Items[].Id',
        'Items[].ImageTags',
        'Items[].IndexNumber',
        'Items[].IndexNumberEnd',
        'Items[].IsFolder',
        'Items[].LocationType',
        'Items[].LockData',
        'Items[].LockedFields',
        'Items[].LockedFields[]',
        'Items[].MediaSegments',
        'Items[].MediaSegments[]',
        'Items[].MediaSegments[].EndTicks',
        'Items[].MediaSegments[].Id',
        'Items[].MediaSegments[].ItemId',
        'Items[].MediaSegments[].StartTicks',
        'Items[].MediaSegments[].Type',
        'Items[].MediaSourceCount',
        'Items[].MediaSources',
        'Items[].MediaSources[]',
        'Items[].MediaSources[].Bitrate',
        'Items[].MediaSources[].Container',
        'Items[].MediaSources[].DefaultAudioStreamIndex',
        'Items[].MediaSources[].DefaultSubtitleStreamIndex',
        'Items[].MediaSources[].DirectStreamUrl',
        'Items[].MediaSources[].ETag',
        'Items[].MediaSources[].Formats',
        'Items[].MediaSources[].Formats[]',
        'Items[].MediaSources[].GenPtsInput',
        'Items[].MediaSources[].HasSegments',
        'Items[].MediaSources[].Id',
        'Items[].MediaSources[].IgnoreDts',
        'Items[].MediaSources[].IgnoreIndex',
        'Items[].MediaSources[].IsInfiniteStream',
        'Items[].MediaSources[].IsRemote',
        'Items[].MediaSources[].MediaAttachments',
        'Items[].MediaSources[].MediaAttachments[]',
        'Items[].MediaSources[].MediaStreams',
        'Items[].MediaSources[].MediaStreams[]',
        'Items[].MediaSources[].MediaStreams[].AspectRatio',
        'Items[].MediaSources[].MediaStreams[].AudioSpatialFormat',
        'Items[].MediaSources[].MediaStreams[].AverageFrameRate',
        'Items[].MediaSources[].MediaStreams[].BitDepth',
        'Items[].MediaSources[].MediaStreams[].BitRate',
        'Items[].MediaSources[].MediaStreams[].ChannelLayout',
        'Items[].MediaSources[].MediaStreams[].Channels',
        'Items[].MediaSources[].MediaStreams[].Codec',
        'Items[].MediaSources[].MediaStreams[].CodecTag',
        'Items[].MediaSources[].MediaStreams[].ColorPrimaries',
        'Items[].MediaSources[].MediaStreams[].ColorSpace',
        'Items[].MediaSources[].MediaStreams[].ColorTransfer',
        'Items[].MediaSources[].MediaStreams[].Comment',
        'Items[].MediaSources[].MediaStreams[].DisplayTitle',
        'Items[].MediaSources[].MediaStreams[].Height',
        'Items[].MediaSources[].MediaStreams[].Index',
        'Items[].MediaSources[].MediaStreams[].IsAVC',
        'Items[].MediaSources[].MediaStreams[].IsAnamorphic',
        'Items[].MediaSources[].MediaStreams[].IsDefault',
        'Items[].MediaSources[].MediaStreams[].IsExternal',
        'Items[].MediaSources[].MediaStreams[].IsForced',
        'Items[].MediaSources[].MediaStreams[].IsHearingImpaired',
        'Items[].MediaSources[].MediaStreams[].IsInterlaced',
        'Items[].MediaSources[].MediaStreams[].IsOriginal',
        'Items[].MediaSources[].MediaStreams[].IsTextSubtitleStream',
        'Items[].MediaSources[].MediaStreams[].Language',
        'Items[].MediaSources[].MediaStreams[].Level',
        'Items[].MediaSources[].MediaStreams[].LocalizedDefault',
        'Items[].MediaSources[].MediaStreams[].LocalizedExternal',
        'Items[].MediaSources[].MediaStreams[].LocalizedForced',
        'Items[].MediaSources[].MediaStreams[].LocalizedHearingImpaired',
        'Items[].MediaSources[].MediaStreams[].LocalizedLanguage',
        'Items[].MediaSources[].MediaStreams[].LocalizedOriginal',
        'Items[].MediaSources[].MediaStreams[].LocalizedUndefined',
        'Items[].MediaSources[].MediaStreams[].NalLengthSize',
        'Items[].MediaSources[].MediaStreams[].PixelFormat',
        'Items[].MediaSources[].MediaStreams[].Profile',
        'Items[].MediaSources[].MediaStreams[].RealFrameRate',
        'Items[].MediaSources[].MediaStreams[].RefFrames',
        'Items[].MediaSources[].MediaStreams[].ReferenceFrameRate',
        'Items[].MediaSources[].MediaStreams[].SampleRate',
        'Items[].MediaSources[].MediaStreams[].Score',
        'Items[].MediaSources[].MediaStreams[].SupportsExternalStream',
        'Items[].MediaSources[].MediaStreams[].TimeBase',
        'Items[].MediaSources[].MediaStreams[].Title',
        'Items[].MediaSources[].MediaStreams[].Type',
        'Items[].MediaSources[].MediaStreams[].VideoRange',
        'Items[].MediaSources[].MediaStreams[].VideoRangeType',
        'Items[].MediaSources[].MediaStreams[].Width',
        'Items[].MediaSources[].Name',
        'Items[].MediaSources[].Path',
        'Items[].MediaSources[].Protocol',
        'Items[].MediaSources[].ReadAtNativeFramerate',
        'Items[].MediaSources[].RequiresClosing',
        'Items[].MediaSources[].RequiresLooping',
        'Items[].MediaSources[].RequiresOpening',
        'Items[].MediaSources[].RunTimeTicks',
        'Items[].MediaSources[].Size',
        'Items[].MediaSources[].SupportsDirectPlay',
        'Items[].MediaSources[].SupportsDirectStream',
        'Items[].MediaSources[].SupportsProbing',
        'Items[].MediaSources[].SupportsTranscoding',
        'Items[].MediaSources[].TranscodingSubProtocol',
        'Items[].MediaSources[].TranscodingUrl',
        'Items[].MediaSources[].Type',
        'Items[].MediaSources[].UseMostCompatibleTranscodingProfile',
        'Items[].MediaSources[].VideoType',
        'Items[].MediaStreams',
        'Items[].MediaStreams[]',
        'Items[].MediaStreams[].AspectRatio',
        'Items[].MediaStreams[].AudioSpatialFormat',
        'Items[].MediaStreams[].AverageFrameRate',
        'Items[].MediaStreams[].BitDepth',
        'Items[].MediaStreams[].BitRate',
        'Items[].MediaStreams[].ChannelLayout',
        'Items[].MediaStreams[].Channels',
        'Items[].MediaStreams[].Codec',
        'Items[].MediaStreams[].CodecTag',
        'Items[].MediaStreams[].ColorPrimaries',
        'Items[].MediaStreams[].ColorSpace',
        'Items[].MediaStreams[].ColorTransfer',
        'Items[].MediaStreams[].Comment',
        'Items[].MediaStreams[].DisplayTitle',
        'Items[].MediaStreams[].Height',
        'Items[].MediaStreams[].Index',
        'Items[].MediaStreams[].IsAVC',
        'Items[].MediaStreams[].IsAnamorphic',
        'Items[].MediaStreams[].IsDefault',
        'Items[].MediaStreams[].IsExternal',
        'Items[].MediaStreams[].IsForced',
        'Items[].MediaStreams[].IsHearingImpaired',
        'Items[].MediaStreams[].IsInterlaced',
        'Items[].MediaStreams[].IsOriginal',
        'Items[].MediaStreams[].IsTextSubtitleStream',
        'Items[].MediaStreams[].Language',
        'Items[].MediaStreams[].Level',
        'Items[].MediaStreams[].LocalizedDefault',
        'Items[].MediaStreams[].LocalizedExternal',
        'Items[].MediaStreams[].LocalizedForced',
        'Items[].MediaStreams[].LocalizedHearingImpaired',
        'Items[].MediaStreams[].LocalizedLanguage',
        'Items[].MediaStreams[].LocalizedOriginal',
        'Items[].MediaStreams[].LocalizedUndefined',
        'Items[].MediaStreams[].NalLengthSize',
        'Items[].MediaStreams[].PixelFormat',
        'Items[].MediaStreams[].Profile',
        'Items[].MediaStreams[].RealFrameRate',
        'Items[].MediaStreams[].RefFrames',
        'Items[].MediaStreams[].ReferenceFrameRate',
        'Items[].MediaStreams[].SampleRate',
        'Items[].MediaStreams[].Score',
        'Items[].MediaStreams[].SupportsExternalStream',
        'Items[].MediaStreams[].TimeBase',
        'Items[].MediaStreams[].Title',
        'Items[].MediaStreams[].Type',
        'Items[].MediaStreams[].VideoRange',
        'Items[].MediaStreams[].VideoRangeType',
        'Items[].MediaStreams[].Width',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].OriginalTitle',
        'Items[].Overview',
        'Items[].ParentBackdropImageTags',
        'Items[].ParentBackdropImageTags[]',
        'Items[].ParentBackdropItemId',
        'Items[].ParentId',
        'Items[].ParentIndexNumber',
        'Items[].ParentLogoImageTag',
        'Items[].ParentLogoItemId',
        'Items[].ParentPrimaryImageItemId',
        'Items[].ParentPrimaryImageTag',
        'Items[].ParentThumbImageTag',
        'Items[].ParentThumbItemId',
        'Items[].Path',
        'Items[].People',
        'Items[].People[]',
        'Items[].People[].Id',
        'Items[].People[].Name',
        'Items[].People[].PrimaryImageTag',
        'Items[].People[].Role',
        'Items[].People[].Type',
        'Items[].PlayAccess',
        'Items[].PremiereDate',
        'Items[].PrimaryImageAspectRatio',
        'Items[].ProductionYear',
        'Items[].RemoteTrailers',
        'Items[].RemoteTrailers[]',
        'Items[].RemoteTrailers[].Name',
        'Items[].RemoteTrailers[].Url',
        'Items[].RunTimeTicks',
        'Items[].SeasonId',
        'Items[].SeasonName',
        'Items[].SeriesId',
        'Items[].SeriesName',
        'Items[].SeriesPrimaryImageTag',
        'Items[].SeriesStudio',
        'Items[].ServerId',
        'Items[].SortName',
        'Items[].Studios',
        'Items[].Studios[]',
        'Items[].Taglines',
        'Items[].Taglines[]',
        'Items[].Tags',
        'Items[].Tags[]',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.ItemId',
        'Items[].UserData.Key',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
        'Items[].UserData.PlayedPercentage',
        'Items[].UserData.UnplayedItemCount',
        'Items[].VideoType',
        'StartIndex',
        'TotalRecordCount',
    )),
    'System-Info-Public': frozenset((
        'Id',
        'LocalAddress',
        'OperatingSystem',
        'ProductName',
        'ServerName',
        'StartupWizardCompleted',
        'Version',
    )),
    'UserItems-Resume': frozenset((
        'Items',
        'Items[]',
        'Items[].BackdropImageTags',
        'Items[].BackdropImageTags[]',
        'Items[].CanDelete',
        'Items[].CanDownload',
        'Items[].ChannelId',
        'Items[].Chapters',
        'Items[].Chapters[]',
        'Items[].Chapters[].ImageDateModified',
        'Items[].Chapters[].Name',
        'Items[].Chapters[].StartPositionTicks',
        'Items[].CommunityRating',
        'Items[].Container',
        'Items[].CriticRating',
        'Items[].CumulativeRunTimeTicks',
        'Items[].DateCreated',
        'Items[].DateModified',
        'Items[].DisplayPreferencesId',
        'Items[].EnableMediaSourceDisplay',
        'Items[].Etag',
        'Items[].ExternalUrls',
        'Items[].ExternalUrls[]',
        'Items[].ExternalUrls[].Name',
        'Items[].ExternalUrls[].Url',
        'Items[].GenreItems',
        'Items[].GenreItems[]',
        'Items[].GenreItems[].Id',
        'Items[].GenreItems[].Name',
        'Items[].Genres',
        'Items[].Genres[]',
        'Items[].HasSubtitles',
        'Items[].Height',
        'Items[].Id',
        'Items[].ImageTags',
        'Items[].IndexNumber',
        'Items[].IndexNumberEnd',
        'Items[].IsFolder',
        'Items[].IsHD',
        'Items[].LocalTrailerCount',
        'Items[].LocationType',
        'Items[].LockData',
        'Items[].LockedFields',
        'Items[].LockedFields[]',
        'Items[].MediaSourceCount',
        'Items[].MediaSources',
        'Items[].MediaSources[]',
        'Items[].MediaSources[].Bitrate',
        'Items[].MediaSources[].Container',
        'Items[].MediaSources[].DefaultAudioStreamIndex',
        'Items[].MediaSources[].DefaultSubtitleStreamIndex',
        'Items[].MediaSources[].DirectStreamUrl',
        'Items[].MediaSources[].ETag',
        'Items[].MediaSources[].Formats',
        'Items[].MediaSources[].Formats[]',
        'Items[].MediaSources[].GenPtsInput',
        'Items[].MediaSources[].HasSegments',
        'Items[].MediaSources[].Id',
        'Items[].MediaSources[].IgnoreDts',
        'Items[].MediaSources[].IgnoreIndex',
        'Items[].MediaSources[].IsInfiniteStream',
        'Items[].MediaSources[].IsRemote',
        'Items[].MediaSources[].MediaAttachments',
        'Items[].MediaSources[].MediaAttachments[]',
        'Items[].MediaSources[].MediaStreams',
        'Items[].MediaSources[].MediaStreams[]',
        'Items[].MediaSources[].MediaStreams[].AspectRatio',
        'Items[].MediaSources[].MediaStreams[].AudioSpatialFormat',
        'Items[].MediaSources[].MediaStreams[].AverageFrameRate',
        'Items[].MediaSources[].MediaStreams[].BitDepth',
        'Items[].MediaSources[].MediaStreams[].BitRate',
        'Items[].MediaSources[].MediaStreams[].BlPresentFlag',
        'Items[].MediaSources[].MediaStreams[].ChannelLayout',
        'Items[].MediaSources[].MediaStreams[].Channels',
        'Items[].MediaSources[].MediaStreams[].Codec',
        'Items[].MediaSources[].MediaStreams[].CodecTag',
        'Items[].MediaSources[].MediaStreams[].ColorPrimaries',
        'Items[].MediaSources[].MediaStreams[].ColorSpace',
        'Items[].MediaSources[].MediaStreams[].ColorTransfer',
        'Items[].MediaSources[].MediaStreams[].Comment',
        'Items[].MediaSources[].MediaStreams[].DisplayTitle',
        'Items[].MediaSources[].MediaStreams[].DvBlSignalCompatibilityId',
        'Items[].MediaSources[].MediaStreams[].DvLevel',
        'Items[].MediaSources[].MediaStreams[].DvProfile',
        'Items[].MediaSources[].MediaStreams[].DvVersionMajor',
        'Items[].MediaSources[].MediaStreams[].DvVersionMinor',
        'Items[].MediaSources[].MediaStreams[].ElPresentFlag',
        'Items[].MediaSources[].MediaStreams[].Hdr10PlusPresentFlag',
        'Items[].MediaSources[].MediaStreams[].Height',
        'Items[].MediaSources[].MediaStreams[].Index',
        'Items[].MediaSources[].MediaStreams[].IsAVC',
        'Items[].MediaSources[].MediaStreams[].IsAnamorphic',
        'Items[].MediaSources[].MediaStreams[].IsDefault',
        'Items[].MediaSources[].MediaStreams[].IsExternal',
        'Items[].MediaSources[].MediaStreams[].IsForced',
        'Items[].MediaSources[].MediaStreams[].IsHearingImpaired',
        'Items[].MediaSources[].MediaStreams[].IsInterlaced',
        'Items[].MediaSources[].MediaStreams[].IsOriginal',
        'Items[].MediaSources[].MediaStreams[].IsTextSubtitleStream',
        'Items[].MediaSources[].MediaStreams[].Language',
        'Items[].MediaSources[].MediaStreams[].Level',
        'Items[].MediaSources[].MediaStreams[].LocalizedDefault',
        'Items[].MediaSources[].MediaStreams[].LocalizedExternal',
        'Items[].MediaSources[].MediaStreams[].LocalizedForced',
        'Items[].MediaSources[].MediaStreams[].LocalizedHearingImpaired',
        'Items[].MediaSources[].MediaStreams[].LocalizedLanguage',
        'Items[].MediaSources[].MediaStreams[].LocalizedOriginal',
        'Items[].MediaSources[].MediaStreams[].LocalizedUndefined',
        'Items[].MediaSources[].MediaStreams[].NalLengthSize',
        'Items[].MediaSources[].MediaStreams[].PixelFormat',
        'Items[].MediaSources[].MediaStreams[].Profile',
        'Items[].MediaSources[].MediaStreams[].RealFrameRate',
        'Items[].MediaSources[].MediaStreams[].RefFrames',
        'Items[].MediaSources[].MediaStreams[].ReferenceFrameRate',
        'Items[].MediaSources[].MediaStreams[].RpuPresentFlag',
        'Items[].MediaSources[].MediaStreams[].SampleRate',
        'Items[].MediaSources[].MediaStreams[].Score',
        'Items[].MediaSources[].MediaStreams[].SupportsExternalStream',
        'Items[].MediaSources[].MediaStreams[].TimeBase',
        'Items[].MediaSources[].MediaStreams[].Title',
        'Items[].MediaSources[].MediaStreams[].Type',
        'Items[].MediaSources[].MediaStreams[].VideoDoViTitle',
        'Items[].MediaSources[].MediaStreams[].VideoRange',
        'Items[].MediaSources[].MediaStreams[].VideoRangeType',
        'Items[].MediaSources[].MediaStreams[].Width',
        'Items[].MediaSources[].Name',
        'Items[].MediaSources[].Path',
        'Items[].MediaSources[].Protocol',
        'Items[].MediaSources[].ReadAtNativeFramerate',
        'Items[].MediaSources[].RequiresClosing',
        'Items[].MediaSources[].RequiresLooping',
        'Items[].MediaSources[].RequiresOpening',
        'Items[].MediaSources[].RunTimeTicks',
        'Items[].MediaSources[].Size',
        'Items[].MediaSources[].SupportsDirectPlay',
        'Items[].MediaSources[].SupportsDirectStream',
        'Items[].MediaSources[].SupportsProbing',
        'Items[].MediaSources[].SupportsTranscoding',
        'Items[].MediaSources[].TranscodingSubProtocol',
        'Items[].MediaSources[].TranscodingUrl',
        'Items[].MediaSources[].Type',
        'Items[].MediaSources[].UseMostCompatibleTranscodingProfile',
        'Items[].MediaSources[].VideoType',
        'Items[].MediaStreams',
        'Items[].MediaStreams[]',
        'Items[].MediaStreams[].AspectRatio',
        'Items[].MediaStreams[].AudioSpatialFormat',
        'Items[].MediaStreams[].AverageFrameRate',
        'Items[].MediaStreams[].BitDepth',
        'Items[].MediaStreams[].BitRate',
        'Items[].MediaStreams[].BlPresentFlag',
        'Items[].MediaStreams[].ChannelLayout',
        'Items[].MediaStreams[].Channels',
        'Items[].MediaStreams[].Codec',
        'Items[].MediaStreams[].CodecTag',
        'Items[].MediaStreams[].ColorPrimaries',
        'Items[].MediaStreams[].ColorSpace',
        'Items[].MediaStreams[].ColorTransfer',
        'Items[].MediaStreams[].Comment',
        'Items[].MediaStreams[].DisplayTitle',
        'Items[].MediaStreams[].DvBlSignalCompatibilityId',
        'Items[].MediaStreams[].DvLevel',
        'Items[].MediaStreams[].DvProfile',
        'Items[].MediaStreams[].DvVersionMajor',
        'Items[].MediaStreams[].DvVersionMinor',
        'Items[].MediaStreams[].ElPresentFlag',
        'Items[].MediaStreams[].Hdr10PlusPresentFlag',
        'Items[].MediaStreams[].Height',
        'Items[].MediaStreams[].Index',
        'Items[].MediaStreams[].IsAVC',
        'Items[].MediaStreams[].IsAnamorphic',
        'Items[].MediaStreams[].IsDefault',
        'Items[].MediaStreams[].IsExternal',
        'Items[].MediaStreams[].IsForced',
        'Items[].MediaStreams[].IsHearingImpaired',
        'Items[].MediaStreams[].IsInterlaced',
        'Items[].MediaStreams[].IsOriginal',
        'Items[].MediaStreams[].IsTextSubtitleStream',
        'Items[].MediaStreams[].Language',
        'Items[].MediaStreams[].Level',
        'Items[].MediaStreams[].LocalizedDefault',
        'Items[].MediaStreams[].LocalizedExternal',
        'Items[].MediaStreams[].LocalizedForced',
        'Items[].MediaStreams[].LocalizedHearingImpaired',
        'Items[].MediaStreams[].LocalizedLanguage',
        'Items[].MediaStreams[].LocalizedOriginal',
        'Items[].MediaStreams[].LocalizedUndefined',
        'Items[].MediaStreams[].NalLengthSize',
        'Items[].MediaStreams[].PixelFormat',
        'Items[].MediaStreams[].Profile',
        'Items[].MediaStreams[].RealFrameRate',
        'Items[].MediaStreams[].RefFrames',
        'Items[].MediaStreams[].ReferenceFrameRate',
        'Items[].MediaStreams[].RpuPresentFlag',
        'Items[].MediaStreams[].SampleRate',
        'Items[].MediaStreams[].Score',
        'Items[].MediaStreams[].SupportsExternalStream',
        'Items[].MediaStreams[].TimeBase',
        'Items[].MediaStreams[].Title',
        'Items[].MediaStreams[].Type',
        'Items[].MediaStreams[].VideoDoViTitle',
        'Items[].MediaStreams[].VideoRange',
        'Items[].MediaStreams[].VideoRangeType',
        'Items[].MediaStreams[].Width',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].OfficialRating',
        'Items[].OriginalLanguage',
        'Items[].OriginalTitle',
        'Items[].Overview',
        'Items[].ParentBackdropImageTags',
        'Items[].ParentBackdropImageTags[]',
        'Items[].ParentBackdropItemId',
        'Items[].ParentId',
        'Items[].ParentIndexNumber',
        'Items[].ParentLogoImageTag',
        'Items[].ParentLogoItemId',
        'Items[].ParentPrimaryImageItemId',
        'Items[].ParentPrimaryImageTag',
        'Items[].ParentThumbImageTag',
        'Items[].ParentThumbItemId',
        'Items[].Path',
        'Items[].People',
        'Items[].People[]',
        'Items[].People[].Id',
        'Items[].People[].Name',
        'Items[].People[].PrimaryImageTag',
        'Items[].People[].Role',
        'Items[].People[].Type',
        'Items[].PlayAccess',
        'Items[].PremiereDate',
        'Items[].PrimaryImageAspectRatio',
        'Items[].ProductionLocations',
        'Items[].ProductionLocations[]',
        'Items[].ProductionYear',
        'Items[].ProviderIds',
        'Items[].RemoteTrailers',
        'Items[].RemoteTrailers[]',
        'Items[].RemoteTrailers[].Name',
        'Items[].RemoteTrailers[].Url',
        'Items[].RunTimeTicks',
        'Items[].SeasonId',
        'Items[].SeasonName',
        'Items[].SeriesId',
        'Items[].SeriesName',
        'Items[].SeriesPrimaryImageTag',
        'Items[].SeriesStudio',
        'Items[].ServerId',
        'Items[].SortName',
        'Items[].SpecialFeatureCount',
        'Items[].Studios',
        'Items[].Studios[]',
        'Items[].Studios[].Id',
        'Items[].Studios[].Name',
        'Items[].Taglines',
        'Items[].Taglines[]',
        'Items[].Tags',
        'Items[].Tags[]',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.ItemId',
        'Items[].UserData.Key',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
        'Items[].UserData.PlayedPercentage',
        'Items[].UserData.UnplayedItemCount',
        'Items[].VideoType',
        'Items[].Width',
        'StartIndex',
        'TotalRecordCount',
    )),
    'Users-uid-Items-BoxSet': frozenset((
        'Items',
        'Items[]',
        'Items[].BackdropImageTags',
        'Items[].BackdropImageTags[]',
        'Items[].CanDelete',
        'Items[].CanDownload',
        'Items[].ChannelId',
        'Items[].ChildCount',
        'Items[].DateCreated',
        'Items[].DateModified',
        'Items[].DisplayOrder',
        'Items[].DisplayPreferencesId',
        'Items[].EnableMediaSourceDisplay',
        'Items[].Etag',
        'Items[].GenreItems',
        'Items[].GenreItems[]',
        'Items[].GenreItems[].Id',
        'Items[].GenreItems[].Name',
        'Items[].Genres',
        'Items[].Genres[]',
        'Items[].Id',
        'Items[].ImageTags',
        'Items[].IsFolder',
        'Items[].LinkedChildren',
        'Items[].LinkedChildren[]',
        'Items[].LinkedChildren[].ItemId',
        'Items[].LinkedChildren[].Type',
        'Items[].LocationType',
        'Items[].LockData',
        'Items[].LockedFields',
        'Items[].LockedFields[]',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].OfficialRating',
        'Items[].Overview',
        'Items[].ParentId',
        'Items[].People',
        'Items[].People[]',
        'Items[].PlayAccess',
        'Items[].PremiereDate',
        'Items[].PrimaryImageAspectRatio',
        'Items[].ProductionYear',
        'Items[].RecursiveItemCount',
        'Items[].RemoteTrailers',
        'Items[].RemoteTrailers[]',
        'Items[].ServerId',
        'Items[].SortName',
        'Items[].Studios',
        'Items[].Studios[]',
        'Items[].Studios[].Id',
        'Items[].Studios[].Name',
        'Items[].Taglines',
        'Items[].Taglines[]',
        'Items[].Tags',
        'Items[].Tags[]',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.ItemId',
        'Items[].UserData.Key',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
        'Items[].UserData.PlayedPercentage',
        'Items[].UserData.UnplayedItemCount',
        'StartIndex',
        'TotalRecordCount',
    )),
    'Users-uid-Items-Episode': frozenset((
        'Items',
        'Items[]',
        'Items[].BackdropImageTags',
        'Items[].BackdropImageTags[]',
        'Items[].CanDelete',
        'Items[].CanDownload',
        'Items[].ChannelId',
        'Items[].CommunityRating',
        'Items[].Container',
        'Items[].DateCreated',
        'Items[].DateModified',
        'Items[].DisplayPreferencesId',
        'Items[].EnableMediaSourceDisplay',
        'Items[].Etag',
        'Items[].GenreItems',
        'Items[].GenreItems[]',
        'Items[].GenreItems[].Id',
        'Items[].GenreItems[].Name',
        'Items[].Genres',
        'Items[].Genres[]',
        'Items[].HasSubtitles',
        'Items[].Id',
        'Items[].ImageTags',
        'Items[].IndexNumber',
        'Items[].IndexNumberEnd',
        'Items[].IsFolder',
        'Items[].IsMissing',
        'Items[].IsVirtualUnaired',
        'Items[].LocationType',
        'Items[].LockData',
        'Items[].LockedFields',
        'Items[].LockedFields[]',
        'Items[].MediaSegments',
        'Items[].MediaSegments[]',
        'Items[].MediaSegments[].EndTicks',
        'Items[].MediaSegments[].Id',
        'Items[].MediaSegments[].ItemId',
        'Items[].MediaSegments[].StartTicks',
        'Items[].MediaSegments[].Type',
        'Items[].MediaSourceCount',
        'Items[].MediaSources',
        'Items[].MediaSources[]',
        'Items[].MediaSources[].Bitrate',
        'Items[].MediaSources[].Container',
        'Items[].MediaSources[].DefaultAudioStreamIndex',
        'Items[].MediaSources[].DefaultSubtitleStreamIndex',
        'Items[].MediaSources[].DirectStreamUrl',
        'Items[].MediaSources[].ETag',
        'Items[].MediaSources[].Formats',
        'Items[].MediaSources[].Formats[]',
        'Items[].MediaSources[].GenPtsInput',
        'Items[].MediaSources[].HasSegments',
        'Items[].MediaSources[].Id',
        'Items[].MediaSources[].IgnoreDts',
        'Items[].MediaSources[].IgnoreIndex',
        'Items[].MediaSources[].IsInfiniteStream',
        'Items[].MediaSources[].IsRemote',
        'Items[].MediaSources[].MediaAttachments',
        'Items[].MediaSources[].MediaAttachments[]',
        'Items[].MediaSources[].MediaStreams',
        'Items[].MediaSources[].MediaStreams[]',
        'Items[].MediaSources[].MediaStreams[].AspectRatio',
        'Items[].MediaSources[].MediaStreams[].AudioSpatialFormat',
        'Items[].MediaSources[].MediaStreams[].AverageFrameRate',
        'Items[].MediaSources[].MediaStreams[].BitDepth',
        'Items[].MediaSources[].MediaStreams[].BitRate',
        'Items[].MediaSources[].MediaStreams[].BlPresentFlag',
        'Items[].MediaSources[].MediaStreams[].ChannelLayout',
        'Items[].MediaSources[].MediaStreams[].Channels',
        'Items[].MediaSources[].MediaStreams[].Codec',
        'Items[].MediaSources[].MediaStreams[].CodecTag',
        'Items[].MediaSources[].MediaStreams[].ColorPrimaries',
        'Items[].MediaSources[].MediaStreams[].ColorSpace',
        'Items[].MediaSources[].MediaStreams[].ColorTransfer',
        'Items[].MediaSources[].MediaStreams[].Comment',
        'Items[].MediaSources[].MediaStreams[].DisplayTitle',
        'Items[].MediaSources[].MediaStreams[].DvBlSignalCompatibilityId',
        'Items[].MediaSources[].MediaStreams[].DvLevel',
        'Items[].MediaSources[].MediaStreams[].DvProfile',
        'Items[].MediaSources[].MediaStreams[].DvVersionMajor',
        'Items[].MediaSources[].MediaStreams[].DvVersionMinor',
        'Items[].MediaSources[].MediaStreams[].ElPresentFlag',
        'Items[].MediaSources[].MediaStreams[].Hdr10PlusPresentFlag',
        'Items[].MediaSources[].MediaStreams[].Height',
        'Items[].MediaSources[].MediaStreams[].Index',
        'Items[].MediaSources[].MediaStreams[].IsAVC',
        'Items[].MediaSources[].MediaStreams[].IsAnamorphic',
        'Items[].MediaSources[].MediaStreams[].IsDefault',
        'Items[].MediaSources[].MediaStreams[].IsExternal',
        'Items[].MediaSources[].MediaStreams[].IsForced',
        'Items[].MediaSources[].MediaStreams[].IsHearingImpaired',
        'Items[].MediaSources[].MediaStreams[].IsInterlaced',
        'Items[].MediaSources[].MediaStreams[].IsOriginal',
        'Items[].MediaSources[].MediaStreams[].IsTextSubtitleStream',
        'Items[].MediaSources[].MediaStreams[].Language',
        'Items[].MediaSources[].MediaStreams[].Level',
        'Items[].MediaSources[].MediaStreams[].LocalizedDefault',
        'Items[].MediaSources[].MediaStreams[].LocalizedExternal',
        'Items[].MediaSources[].MediaStreams[].LocalizedForced',
        'Items[].MediaSources[].MediaStreams[].LocalizedHearingImpaired',
        'Items[].MediaSources[].MediaStreams[].LocalizedLanguage',
        'Items[].MediaSources[].MediaStreams[].LocalizedOriginal',
        'Items[].MediaSources[].MediaStreams[].LocalizedUndefined',
        'Items[].MediaSources[].MediaStreams[].NalLengthSize',
        'Items[].MediaSources[].MediaStreams[].PixelFormat',
        'Items[].MediaSources[].MediaStreams[].Profile',
        'Items[].MediaSources[].MediaStreams[].RealFrameRate',
        'Items[].MediaSources[].MediaStreams[].RefFrames',
        'Items[].MediaSources[].MediaStreams[].ReferenceFrameRate',
        'Items[].MediaSources[].MediaStreams[].RpuPresentFlag',
        'Items[].MediaSources[].MediaStreams[].SampleRate',
        'Items[].MediaSources[].MediaStreams[].Score',
        'Items[].MediaSources[].MediaStreams[].SupportsExternalStream',
        'Items[].MediaSources[].MediaStreams[].TimeBase',
        'Items[].MediaSources[].MediaStreams[].Title',
        'Items[].MediaSources[].MediaStreams[].Type',
        'Items[].MediaSources[].MediaStreams[].VideoDoViTitle',
        'Items[].MediaSources[].MediaStreams[].VideoRange',
        'Items[].MediaSources[].MediaStreams[].VideoRangeType',
        'Items[].MediaSources[].MediaStreams[].Width',
        'Items[].MediaSources[].Name',
        'Items[].MediaSources[].Path',
        'Items[].MediaSources[].Protocol',
        'Items[].MediaSources[].ReadAtNativeFramerate',
        'Items[].MediaSources[].RequiresClosing',
        'Items[].MediaSources[].RequiresLooping',
        'Items[].MediaSources[].RequiresOpening',
        'Items[].MediaSources[].RunTimeTicks',
        'Items[].MediaSources[].Size',
        'Items[].MediaSources[].SupportsDirectPlay',
        'Items[].MediaSources[].SupportsDirectStream',
        'Items[].MediaSources[].SupportsProbing',
        'Items[].MediaSources[].SupportsTranscoding',
        'Items[].MediaSources[].TranscodingSubProtocol',
        'Items[].MediaSources[].TranscodingUrl',
        'Items[].MediaSources[].Type',
        'Items[].MediaSources[].UseMostCompatibleTranscodingProfile',
        'Items[].MediaSources[].VideoType',
        'Items[].MediaStreams',
        'Items[].MediaStreams[]',
        'Items[].MediaStreams[].AspectRatio',
        'Items[].MediaStreams[].AudioSpatialFormat',
        'Items[].MediaStreams[].AverageFrameRate',
        'Items[].MediaStreams[].BitDepth',
        'Items[].MediaStreams[].BitRate',
        'Items[].MediaStreams[].BlPresentFlag',
        'Items[].MediaStreams[].ChannelLayout',
        'Items[].MediaStreams[].Channels',
        'Items[].MediaStreams[].Codec',
        'Items[].MediaStreams[].CodecTag',
        'Items[].MediaStreams[].ColorPrimaries',
        'Items[].MediaStreams[].ColorSpace',
        'Items[].MediaStreams[].ColorTransfer',
        'Items[].MediaStreams[].Comment',
        'Items[].MediaStreams[].DisplayTitle',
        'Items[].MediaStreams[].DvBlSignalCompatibilityId',
        'Items[].MediaStreams[].DvLevel',
        'Items[].MediaStreams[].DvProfile',
        'Items[].MediaStreams[].DvVersionMajor',
        'Items[].MediaStreams[].DvVersionMinor',
        'Items[].MediaStreams[].ElPresentFlag',
        'Items[].MediaStreams[].Hdr10PlusPresentFlag',
        'Items[].MediaStreams[].Height',
        'Items[].MediaStreams[].Index',
        'Items[].MediaStreams[].IsAVC',
        'Items[].MediaStreams[].IsAnamorphic',
        'Items[].MediaStreams[].IsDefault',
        'Items[].MediaStreams[].IsExternal',
        'Items[].MediaStreams[].IsForced',
        'Items[].MediaStreams[].IsHearingImpaired',
        'Items[].MediaStreams[].IsInterlaced',
        'Items[].MediaStreams[].IsOriginal',
        'Items[].MediaStreams[].IsTextSubtitleStream',
        'Items[].MediaStreams[].Language',
        'Items[].MediaStreams[].Level',
        'Items[].MediaStreams[].LocalizedDefault',
        'Items[].MediaStreams[].LocalizedExternal',
        'Items[].MediaStreams[].LocalizedForced',
        'Items[].MediaStreams[].LocalizedHearingImpaired',
        'Items[].MediaStreams[].LocalizedLanguage',
        'Items[].MediaStreams[].LocalizedOriginal',
        'Items[].MediaStreams[].LocalizedUndefined',
        'Items[].MediaStreams[].NalLengthSize',
        'Items[].MediaStreams[].PixelFormat',
        'Items[].MediaStreams[].Profile',
        'Items[].MediaStreams[].RealFrameRate',
        'Items[].MediaStreams[].RefFrames',
        'Items[].MediaStreams[].ReferenceFrameRate',
        'Items[].MediaStreams[].RpuPresentFlag',
        'Items[].MediaStreams[].SampleRate',
        'Items[].MediaStreams[].Score',
        'Items[].MediaStreams[].SupportsExternalStream',
        'Items[].MediaStreams[].TimeBase',
        'Items[].MediaStreams[].Title',
        'Items[].MediaStreams[].Type',
        'Items[].MediaStreams[].VideoDoViTitle',
        'Items[].MediaStreams[].VideoRange',
        'Items[].MediaStreams[].VideoRangeType',
        'Items[].MediaStreams[].Width',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].OriginalTitle',
        'Items[].Overview',
        'Items[].ParentBackdropImageTags',
        'Items[].ParentBackdropImageTags[]',
        'Items[].ParentBackdropItemId',
        'Items[].ParentId',
        'Items[].ParentIndexNumber',
        'Items[].ParentLogoImageTag',
        'Items[].ParentLogoItemId',
        'Items[].ParentPrimaryImageItemId',
        'Items[].ParentPrimaryImageTag',
        'Items[].ParentThumbImageTag',
        'Items[].ParentThumbItemId',
        'Items[].Path',
        'Items[].People',
        'Items[].People[]',
        'Items[].People[].Id',
        'Items[].People[].Name',
        'Items[].People[].PrimaryImageTag',
        'Items[].People[].Role',
        'Items[].People[].Type',
        'Items[].PlayAccess',
        'Items[].PremiereDate',
        'Items[].PrimaryImageAspectRatio',
        'Items[].ProductionYear',
        'Items[].RemoteTrailers',
        'Items[].RemoteTrailers[]',
        'Items[].RemoteTrailers[].Name',
        'Items[].RemoteTrailers[].Url',
        'Items[].RunTimeTicks',
        'Items[].SeasonId',
        'Items[].SeasonName',
        'Items[].SeriesId',
        'Items[].SeriesName',
        'Items[].SeriesPrimaryImageTag',
        'Items[].SeriesStudio',
        'Items[].ServerId',
        'Items[].SortName',
        'Items[].Studios',
        'Items[].Studios[]',
        'Items[].Taglines',
        'Items[].Taglines[]',
        'Items[].Tags',
        'Items[].Tags[]',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.ItemId',
        'Items[].UserData.Key',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
        'Items[].UserData.PlayedPercentage',
        'Items[].UserData.UnplayedItemCount',
        'Items[].VideoType',
        'StartIndex',
        'TotalRecordCount',
    )),
    'Users-uid-Items-Latest-Episode': frozenset((
        '[]',
        '[].BackdropImageTags',
        '[].BackdropImageTags[]',
        '[].CanDelete',
        '[].CanDownload',
        '[].ChannelId',
        '[].CommunityRating',
        '[].Container',
        '[].DateCreated',
        '[].DateModified',
        '[].DisplayPreferencesId',
        '[].EnableMediaSourceDisplay',
        '[].Etag',
        '[].GenreItems',
        '[].GenreItems[]',
        '[].GenreItems[].Id',
        '[].GenreItems[].Name',
        '[].Genres',
        '[].Genres[]',
        '[].HasSubtitles',
        '[].Id',
        '[].ImageTags',
        '[].IndexNumber',
        '[].IndexNumberEnd',
        '[].IsFolder',
        '[].IsMissing',
        '[].IsVirtualUnaired',
        '[].LocationType',
        '[].LockData',
        '[].LockedFields',
        '[].LockedFields[]',
        '[].MediaSegments',
        '[].MediaSegments[]',
        '[].MediaSegments[].EndTicks',
        '[].MediaSegments[].Id',
        '[].MediaSegments[].ItemId',
        '[].MediaSegments[].StartTicks',
        '[].MediaSegments[].Type',
        '[].MediaSourceCount',
        '[].MediaSources',
        '[].MediaSources[]',
        '[].MediaSources[].Bitrate',
        '[].MediaSources[].Container',
        '[].MediaSources[].DefaultAudioStreamIndex',
        '[].MediaSources[].DefaultSubtitleStreamIndex',
        '[].MediaSources[].DirectStreamUrl',
        '[].MediaSources[].ETag',
        '[].MediaSources[].Formats',
        '[].MediaSources[].Formats[]',
        '[].MediaSources[].GenPtsInput',
        '[].MediaSources[].HasSegments',
        '[].MediaSources[].Id',
        '[].MediaSources[].IgnoreDts',
        '[].MediaSources[].IgnoreIndex',
        '[].MediaSources[].IsInfiniteStream',
        '[].MediaSources[].IsRemote',
        '[].MediaSources[].MediaAttachments',
        '[].MediaSources[].MediaAttachments[]',
        '[].MediaSources[].MediaStreams',
        '[].MediaSources[].MediaStreams[]',
        '[].MediaSources[].MediaStreams[].AspectRatio',
        '[].MediaSources[].MediaStreams[].AudioSpatialFormat',
        '[].MediaSources[].MediaStreams[].AverageFrameRate',
        '[].MediaSources[].MediaStreams[].BitDepth',
        '[].MediaSources[].MediaStreams[].BitRate',
        '[].MediaSources[].MediaStreams[].BlPresentFlag',
        '[].MediaSources[].MediaStreams[].ChannelLayout',
        '[].MediaSources[].MediaStreams[].Channels',
        '[].MediaSources[].MediaStreams[].Codec',
        '[].MediaSources[].MediaStreams[].CodecTag',
        '[].MediaSources[].MediaStreams[].ColorPrimaries',
        '[].MediaSources[].MediaStreams[].ColorSpace',
        '[].MediaSources[].MediaStreams[].ColorTransfer',
        '[].MediaSources[].MediaStreams[].Comment',
        '[].MediaSources[].MediaStreams[].DisplayTitle',
        '[].MediaSources[].MediaStreams[].DvBlSignalCompatibilityId',
        '[].MediaSources[].MediaStreams[].DvLevel',
        '[].MediaSources[].MediaStreams[].DvProfile',
        '[].MediaSources[].MediaStreams[].DvVersionMajor',
        '[].MediaSources[].MediaStreams[].DvVersionMinor',
        '[].MediaSources[].MediaStreams[].ElPresentFlag',
        '[].MediaSources[].MediaStreams[].Hdr10PlusPresentFlag',
        '[].MediaSources[].MediaStreams[].Height',
        '[].MediaSources[].MediaStreams[].Index',
        '[].MediaSources[].MediaStreams[].IsAVC',
        '[].MediaSources[].MediaStreams[].IsAnamorphic',
        '[].MediaSources[].MediaStreams[].IsDefault',
        '[].MediaSources[].MediaStreams[].IsExternal',
        '[].MediaSources[].MediaStreams[].IsForced',
        '[].MediaSources[].MediaStreams[].IsHearingImpaired',
        '[].MediaSources[].MediaStreams[].IsInterlaced',
        '[].MediaSources[].MediaStreams[].IsOriginal',
        '[].MediaSources[].MediaStreams[].IsTextSubtitleStream',
        '[].MediaSources[].MediaStreams[].Language',
        '[].MediaSources[].MediaStreams[].Level',
        '[].MediaSources[].MediaStreams[].LocalizedDefault',
        '[].MediaSources[].MediaStreams[].LocalizedExternal',
        '[].MediaSources[].MediaStreams[].LocalizedForced',
        '[].MediaSources[].MediaStreams[].LocalizedHearingImpaired',
        '[].MediaSources[].MediaStreams[].LocalizedLanguage',
        '[].MediaSources[].MediaStreams[].LocalizedOriginal',
        '[].MediaSources[].MediaStreams[].LocalizedUndefined',
        '[].MediaSources[].MediaStreams[].NalLengthSize',
        '[].MediaSources[].MediaStreams[].PixelFormat',
        '[].MediaSources[].MediaStreams[].Profile',
        '[].MediaSources[].MediaStreams[].RealFrameRate',
        '[].MediaSources[].MediaStreams[].RefFrames',
        '[].MediaSources[].MediaStreams[].ReferenceFrameRate',
        '[].MediaSources[].MediaStreams[].RpuPresentFlag',
        '[].MediaSources[].MediaStreams[].SampleRate',
        '[].MediaSources[].MediaStreams[].Score',
        '[].MediaSources[].MediaStreams[].SupportsExternalStream',
        '[].MediaSources[].MediaStreams[].TimeBase',
        '[].MediaSources[].MediaStreams[].Title',
        '[].MediaSources[].MediaStreams[].Type',
        '[].MediaSources[].MediaStreams[].VideoDoViTitle',
        '[].MediaSources[].MediaStreams[].VideoRange',
        '[].MediaSources[].MediaStreams[].VideoRangeType',
        '[].MediaSources[].MediaStreams[].Width',
        '[].MediaSources[].Name',
        '[].MediaSources[].Path',
        '[].MediaSources[].Protocol',
        '[].MediaSources[].ReadAtNativeFramerate',
        '[].MediaSources[].RequiresClosing',
        '[].MediaSources[].RequiresLooping',
        '[].MediaSources[].RequiresOpening',
        '[].MediaSources[].RunTimeTicks',
        '[].MediaSources[].Size',
        '[].MediaSources[].SupportsDirectPlay',
        '[].MediaSources[].SupportsDirectStream',
        '[].MediaSources[].SupportsProbing',
        '[].MediaSources[].SupportsTranscoding',
        '[].MediaSources[].TranscodingSubProtocol',
        '[].MediaSources[].TranscodingUrl',
        '[].MediaSources[].Type',
        '[].MediaSources[].UseMostCompatibleTranscodingProfile',
        '[].MediaSources[].VideoType',
        '[].MediaStreams',
        '[].MediaStreams[]',
        '[].MediaStreams[].AspectRatio',
        '[].MediaStreams[].AudioSpatialFormat',
        '[].MediaStreams[].AverageFrameRate',
        '[].MediaStreams[].BitDepth',
        '[].MediaStreams[].BitRate',
        '[].MediaStreams[].BlPresentFlag',
        '[].MediaStreams[].ChannelLayout',
        '[].MediaStreams[].Channels',
        '[].MediaStreams[].Codec',
        '[].MediaStreams[].CodecTag',
        '[].MediaStreams[].ColorPrimaries',
        '[].MediaStreams[].ColorSpace',
        '[].MediaStreams[].ColorTransfer',
        '[].MediaStreams[].Comment',
        '[].MediaStreams[].DisplayTitle',
        '[].MediaStreams[].DvBlSignalCompatibilityId',
        '[].MediaStreams[].DvLevel',
        '[].MediaStreams[].DvProfile',
        '[].MediaStreams[].DvVersionMajor',
        '[].MediaStreams[].DvVersionMinor',
        '[].MediaStreams[].ElPresentFlag',
        '[].MediaStreams[].Hdr10PlusPresentFlag',
        '[].MediaStreams[].Height',
        '[].MediaStreams[].Index',
        '[].MediaStreams[].IsAVC',
        '[].MediaStreams[].IsAnamorphic',
        '[].MediaStreams[].IsDefault',
        '[].MediaStreams[].IsExternal',
        '[].MediaStreams[].IsForced',
        '[].MediaStreams[].IsHearingImpaired',
        '[].MediaStreams[].IsInterlaced',
        '[].MediaStreams[].IsOriginal',
        '[].MediaStreams[].IsTextSubtitleStream',
        '[].MediaStreams[].Language',
        '[].MediaStreams[].Level',
        '[].MediaStreams[].LocalizedDefault',
        '[].MediaStreams[].LocalizedExternal',
        '[].MediaStreams[].LocalizedForced',
        '[].MediaStreams[].LocalizedHearingImpaired',
        '[].MediaStreams[].LocalizedLanguage',
        '[].MediaStreams[].LocalizedOriginal',
        '[].MediaStreams[].LocalizedUndefined',
        '[].MediaStreams[].NalLengthSize',
        '[].MediaStreams[].PixelFormat',
        '[].MediaStreams[].Profile',
        '[].MediaStreams[].RealFrameRate',
        '[].MediaStreams[].RefFrames',
        '[].MediaStreams[].ReferenceFrameRate',
        '[].MediaStreams[].RpuPresentFlag',
        '[].MediaStreams[].SampleRate',
        '[].MediaStreams[].Score',
        '[].MediaStreams[].SupportsExternalStream',
        '[].MediaStreams[].TimeBase',
        '[].MediaStreams[].Title',
        '[].MediaStreams[].Type',
        '[].MediaStreams[].VideoDoViTitle',
        '[].MediaStreams[].VideoRange',
        '[].MediaStreams[].VideoRangeType',
        '[].MediaStreams[].Width',
        '[].MediaType',
        '[].Name',
        '[].OriginalTitle',
        '[].Overview',
        '[].ParentBackdropImageTags',
        '[].ParentBackdropImageTags[]',
        '[].ParentBackdropItemId',
        '[].ParentId',
        '[].ParentIndexNumber',
        '[].ParentLogoImageTag',
        '[].ParentLogoItemId',
        '[].ParentPrimaryImageItemId',
        '[].ParentPrimaryImageTag',
        '[].ParentThumbImageTag',
        '[].ParentThumbItemId',
        '[].Path',
        '[].People',
        '[].People[]',
        '[].People[].Id',
        '[].People[].Name',
        '[].People[].PrimaryImageTag',
        '[].People[].Role',
        '[].People[].Type',
        '[].PlayAccess',
        '[].PremiereDate',
        '[].PrimaryImageAspectRatio',
        '[].ProductionYear',
        '[].RemoteTrailers',
        '[].RemoteTrailers[]',
        '[].RemoteTrailers[].Name',
        '[].RemoteTrailers[].Url',
        '[].RunTimeTicks',
        '[].SeasonId',
        '[].SeasonName',
        '[].SeriesId',
        '[].SeriesName',
        '[].SeriesPrimaryImageTag',
        '[].SeriesStudio',
        '[].ServerId',
        '[].SortName',
        '[].Studios',
        '[].Studios[]',
        '[].Taglines',
        '[].Taglines[]',
        '[].Tags',
        '[].Tags[]',
        '[].Type',
        '[].UserData',
        '[].UserData.IsFavorite',
        '[].UserData.ItemId',
        '[].UserData.Key',
        '[].UserData.LastPlayedDate',
        '[].UserData.PlayCount',
        '[].UserData.PlaybackPositionTicks',
        '[].UserData.Played',
        '[].UserData.PlayedPercentage',
        '[].UserData.UnplayedItemCount',
        '[].VideoType',
    )),
    'Users-uid-Items-Latest-Movie': frozenset((
        '[]',
        '[].BackdropImageTags',
        '[].BackdropImageTags[]',
        '[].CanDelete',
        '[].CanDownload',
        '[].ChannelId',
        '[].Chapters',
        '[].Chapters[]',
        '[].Chapters[].ImageDateModified',
        '[].Chapters[].Name',
        '[].Chapters[].StartPositionTicks',
        '[].CommunityRating',
        '[].Container',
        '[].CriticRating',
        '[].CumulativeRunTimeTicks',
        '[].DateCreated',
        '[].DateModified',
        '[].DisplayPreferencesId',
        '[].EnableMediaSourceDisplay',
        '[].Etag',
        '[].ExternalUrls',
        '[].ExternalUrls[]',
        '[].ExternalUrls[].Name',
        '[].ExternalUrls[].Url',
        '[].GenreItems',
        '[].GenreItems[]',
        '[].GenreItems[].Id',
        '[].GenreItems[].Name',
        '[].Genres',
        '[].Genres[]',
        '[].HasSubtitles',
        '[].Height',
        '[].Id',
        '[].ImageTags',
        '[].IsFolder',
        '[].IsHD',
        '[].LocalTrailerCount',
        '[].LocationType',
        '[].LockData',
        '[].LockedFields',
        '[].LockedFields[]',
        '[].MediaSourceCount',
        '[].MediaSources',
        '[].MediaSources[]',
        '[].MediaSources[].Bitrate',
        '[].MediaSources[].Container',
        '[].MediaSources[].DefaultAudioStreamIndex',
        '[].MediaSources[].DefaultSubtitleStreamIndex',
        '[].MediaSources[].DirectStreamUrl',
        '[].MediaSources[].ETag',
        '[].MediaSources[].Formats',
        '[].MediaSources[].Formats[]',
        '[].MediaSources[].GenPtsInput',
        '[].MediaSources[].HasSegments',
        '[].MediaSources[].Id',
        '[].MediaSources[].IgnoreDts',
        '[].MediaSources[].IgnoreIndex',
        '[].MediaSources[].IsInfiniteStream',
        '[].MediaSources[].IsRemote',
        '[].MediaSources[].MediaAttachments',
        '[].MediaSources[].MediaAttachments[]',
        '[].MediaSources[].MediaStreams',
        '[].MediaSources[].MediaStreams[]',
        '[].MediaSources[].MediaStreams[].AspectRatio',
        '[].MediaSources[].MediaStreams[].AudioSpatialFormat',
        '[].MediaSources[].MediaStreams[].AverageFrameRate',
        '[].MediaSources[].MediaStreams[].BitDepth',
        '[].MediaSources[].MediaStreams[].BitRate',
        '[].MediaSources[].MediaStreams[].BlPresentFlag',
        '[].MediaSources[].MediaStreams[].ChannelLayout',
        '[].MediaSources[].MediaStreams[].Channels',
        '[].MediaSources[].MediaStreams[].Codec',
        '[].MediaSources[].MediaStreams[].CodecTag',
        '[].MediaSources[].MediaStreams[].ColorPrimaries',
        '[].MediaSources[].MediaStreams[].ColorSpace',
        '[].MediaSources[].MediaStreams[].ColorTransfer',
        '[].MediaSources[].MediaStreams[].Comment',
        '[].MediaSources[].MediaStreams[].DeliveryUrl',
        '[].MediaSources[].MediaStreams[].DisplayTitle',
        '[].MediaSources[].MediaStreams[].DvBlSignalCompatibilityId',
        '[].MediaSources[].MediaStreams[].DvLevel',
        '[].MediaSources[].MediaStreams[].DvProfile',
        '[].MediaSources[].MediaStreams[].DvVersionMajor',
        '[].MediaSources[].MediaStreams[].DvVersionMinor',
        '[].MediaSources[].MediaStreams[].ElPresentFlag',
        '[].MediaSources[].MediaStreams[].Hdr10PlusPresentFlag',
        '[].MediaSources[].MediaStreams[].Height',
        '[].MediaSources[].MediaStreams[].Index',
        '[].MediaSources[].MediaStreams[].IsAVC',
        '[].MediaSources[].MediaStreams[].IsAnamorphic',
        '[].MediaSources[].MediaStreams[].IsDefault',
        '[].MediaSources[].MediaStreams[].IsExternal',
        '[].MediaSources[].MediaStreams[].IsForced',
        '[].MediaSources[].MediaStreams[].IsHearingImpaired',
        '[].MediaSources[].MediaStreams[].IsInterlaced',
        '[].MediaSources[].MediaStreams[].IsOriginal',
        '[].MediaSources[].MediaStreams[].IsTextSubtitleStream',
        '[].MediaSources[].MediaStreams[].Language',
        '[].MediaSources[].MediaStreams[].Level',
        '[].MediaSources[].MediaStreams[].LocalizedDefault',
        '[].MediaSources[].MediaStreams[].LocalizedExternal',
        '[].MediaSources[].MediaStreams[].LocalizedForced',
        '[].MediaSources[].MediaStreams[].LocalizedHearingImpaired',
        '[].MediaSources[].MediaStreams[].LocalizedLanguage',
        '[].MediaSources[].MediaStreams[].LocalizedOriginal',
        '[].MediaSources[].MediaStreams[].LocalizedUndefined',
        '[].MediaSources[].MediaStreams[].NalLengthSize',
        '[].MediaSources[].MediaStreams[].PixelFormat',
        '[].MediaSources[].MediaStreams[].Profile',
        '[].MediaSources[].MediaStreams[].RealFrameRate',
        '[].MediaSources[].MediaStreams[].RefFrames',
        '[].MediaSources[].MediaStreams[].ReferenceFrameRate',
        '[].MediaSources[].MediaStreams[].RpuPresentFlag',
        '[].MediaSources[].MediaStreams[].SampleRate',
        '[].MediaSources[].MediaStreams[].Score',
        '[].MediaSources[].MediaStreams[].SupportsExternalStream',
        '[].MediaSources[].MediaStreams[].TimeBase',
        '[].MediaSources[].MediaStreams[].Title',
        '[].MediaSources[].MediaStreams[].Type',
        '[].MediaSources[].MediaStreams[].VideoDoViTitle',
        '[].MediaSources[].MediaStreams[].VideoRange',
        '[].MediaSources[].MediaStreams[].VideoRangeType',
        '[].MediaSources[].MediaStreams[].Width',
        '[].MediaSources[].Name',
        '[].MediaSources[].Path',
        '[].MediaSources[].Protocol',
        '[].MediaSources[].ReadAtNativeFramerate',
        '[].MediaSources[].RequiresClosing',
        '[].MediaSources[].RequiresLooping',
        '[].MediaSources[].RequiresOpening',
        '[].MediaSources[].RunTimeTicks',
        '[].MediaSources[].Size',
        '[].MediaSources[].SupportsDirectPlay',
        '[].MediaSources[].SupportsDirectStream',
        '[].MediaSources[].SupportsProbing',
        '[].MediaSources[].SupportsTranscoding',
        '[].MediaSources[].TranscodingSubProtocol',
        '[].MediaSources[].TranscodingUrl',
        '[].MediaSources[].Type',
        '[].MediaSources[].UseMostCompatibleTranscodingProfile',
        '[].MediaSources[].VideoType',
        '[].MediaStreams',
        '[].MediaStreams[]',
        '[].MediaStreams[].AspectRatio',
        '[].MediaStreams[].AudioSpatialFormat',
        '[].MediaStreams[].AverageFrameRate',
        '[].MediaStreams[].BitDepth',
        '[].MediaStreams[].BitRate',
        '[].MediaStreams[].BlPresentFlag',
        '[].MediaStreams[].ChannelLayout',
        '[].MediaStreams[].Channels',
        '[].MediaStreams[].Codec',
        '[].MediaStreams[].CodecTag',
        '[].MediaStreams[].ColorPrimaries',
        '[].MediaStreams[].ColorSpace',
        '[].MediaStreams[].ColorTransfer',
        '[].MediaStreams[].Comment',
        '[].MediaStreams[].DeliveryUrl',
        '[].MediaStreams[].DisplayTitle',
        '[].MediaStreams[].DvBlSignalCompatibilityId',
        '[].MediaStreams[].DvLevel',
        '[].MediaStreams[].DvProfile',
        '[].MediaStreams[].DvVersionMajor',
        '[].MediaStreams[].DvVersionMinor',
        '[].MediaStreams[].ElPresentFlag',
        '[].MediaStreams[].Hdr10PlusPresentFlag',
        '[].MediaStreams[].Height',
        '[].MediaStreams[].Index',
        '[].MediaStreams[].IsAVC',
        '[].MediaStreams[].IsAnamorphic',
        '[].MediaStreams[].IsDefault',
        '[].MediaStreams[].IsExternal',
        '[].MediaStreams[].IsForced',
        '[].MediaStreams[].IsHearingImpaired',
        '[].MediaStreams[].IsInterlaced',
        '[].MediaStreams[].IsOriginal',
        '[].MediaStreams[].IsTextSubtitleStream',
        '[].MediaStreams[].Language',
        '[].MediaStreams[].Level',
        '[].MediaStreams[].LocalizedDefault',
        '[].MediaStreams[].LocalizedExternal',
        '[].MediaStreams[].LocalizedForced',
        '[].MediaStreams[].LocalizedHearingImpaired',
        '[].MediaStreams[].LocalizedLanguage',
        '[].MediaStreams[].LocalizedOriginal',
        '[].MediaStreams[].LocalizedUndefined',
        '[].MediaStreams[].NalLengthSize',
        '[].MediaStreams[].PixelFormat',
        '[].MediaStreams[].Profile',
        '[].MediaStreams[].RealFrameRate',
        '[].MediaStreams[].RefFrames',
        '[].MediaStreams[].ReferenceFrameRate',
        '[].MediaStreams[].RpuPresentFlag',
        '[].MediaStreams[].SampleRate',
        '[].MediaStreams[].Score',
        '[].MediaStreams[].SupportsExternalStream',
        '[].MediaStreams[].TimeBase',
        '[].MediaStreams[].Title',
        '[].MediaStreams[].Type',
        '[].MediaStreams[].VideoDoViTitle',
        '[].MediaStreams[].VideoRange',
        '[].MediaStreams[].VideoRangeType',
        '[].MediaStreams[].Width',
        '[].MediaType',
        '[].Name',
        '[].OfficialRating',
        '[].OriginalLanguage',
        '[].OriginalTitle',
        '[].Overview',
        '[].ParentId',
        '[].Path',
        '[].People',
        '[].People[]',
        '[].People[].Id',
        '[].People[].Name',
        '[].People[].PrimaryImageTag',
        '[].People[].Role',
        '[].People[].Type',
        '[].PlayAccess',
        '[].PremiereDate',
        '[].PrimaryImageAspectRatio',
        '[].ProductionLocations',
        '[].ProductionLocations[]',
        '[].ProductionYear',
        '[].ProviderIds',
        '[].RemoteTrailers',
        '[].RemoteTrailers[]',
        '[].RemoteTrailers[].Name',
        '[].RemoteTrailers[].Url',
        '[].RunTimeTicks',
        '[].ServerId',
        '[].SortName',
        '[].SpecialFeatureCount',
        '[].Studios',
        '[].Studios[]',
        '[].Studios[].Id',
        '[].Studios[].Name',
        '[].Taglines',
        '[].Taglines[]',
        '[].Tags',
        '[].Tags[]',
        '[].Type',
        '[].UserData',
        '[].UserData.IsFavorite',
        '[].UserData.ItemId',
        '[].UserData.Key',
        '[].UserData.LastPlayedDate',
        '[].UserData.PlayCount',
        '[].UserData.PlaybackPositionTicks',
        '[].UserData.Played',
        '[].UserData.PlayedPercentage',
        '[].UserData.UnplayedItemCount',
        '[].VideoType',
        '[].Width',
    )),
    'Users-uid-Items-Movie': frozenset((
        'Items',
        'Items[]',
        'Items[].BackdropImageTags',
        'Items[].BackdropImageTags[]',
        'Items[].CanDelete',
        'Items[].CanDownload',
        'Items[].ChannelId',
        'Items[].Chapters',
        'Items[].Chapters[]',
        'Items[].Chapters[].ImageDateModified',
        'Items[].Chapters[].Name',
        'Items[].Chapters[].StartPositionTicks',
        'Items[].CommunityRating',
        'Items[].Container',
        'Items[].CriticRating',
        'Items[].CumulativeRunTimeTicks',
        'Items[].DateCreated',
        'Items[].DateModified',
        'Items[].DisplayPreferencesId',
        'Items[].EnableMediaSourceDisplay',
        'Items[].Etag',
        'Items[].ExternalUrls',
        'Items[].ExternalUrls[]',
        'Items[].ExternalUrls[].Name',
        'Items[].ExternalUrls[].Url',
        'Items[].GenreItems',
        'Items[].GenreItems[]',
        'Items[].GenreItems[].Id',
        'Items[].GenreItems[].Name',
        'Items[].Genres',
        'Items[].Genres[]',
        'Items[].HasSubtitles',
        'Items[].Height',
        'Items[].Id',
        'Items[].ImageTags',
        'Items[].IsFolder',
        'Items[].IsHD',
        'Items[].LocalTrailerCount',
        'Items[].LocationType',
        'Items[].LockData',
        'Items[].LockedFields',
        'Items[].LockedFields[]',
        'Items[].MediaSourceCount',
        'Items[].MediaSources',
        'Items[].MediaSources[]',
        'Items[].MediaSources[].Bitrate',
        'Items[].MediaSources[].Container',
        'Items[].MediaSources[].DefaultAudioStreamIndex',
        'Items[].MediaSources[].DefaultSubtitleStreamIndex',
        'Items[].MediaSources[].DirectStreamUrl',
        'Items[].MediaSources[].ETag',
        'Items[].MediaSources[].Formats',
        'Items[].MediaSources[].Formats[]',
        'Items[].MediaSources[].GenPtsInput',
        'Items[].MediaSources[].HasSegments',
        'Items[].MediaSources[].Id',
        'Items[].MediaSources[].IgnoreDts',
        'Items[].MediaSources[].IgnoreIndex',
        'Items[].MediaSources[].IsInfiniteStream',
        'Items[].MediaSources[].IsRemote',
        'Items[].MediaSources[].MediaAttachments',
        'Items[].MediaSources[].MediaAttachments[]',
        'Items[].MediaSources[].MediaStreams',
        'Items[].MediaSources[].MediaStreams[]',
        'Items[].MediaSources[].MediaStreams[].AspectRatio',
        'Items[].MediaSources[].MediaStreams[].AudioSpatialFormat',
        'Items[].MediaSources[].MediaStreams[].AverageFrameRate',
        'Items[].MediaSources[].MediaStreams[].BitDepth',
        'Items[].MediaSources[].MediaStreams[].BitRate',
        'Items[].MediaSources[].MediaStreams[].BlPresentFlag',
        'Items[].MediaSources[].MediaStreams[].ChannelLayout',
        'Items[].MediaSources[].MediaStreams[].Channels',
        'Items[].MediaSources[].MediaStreams[].Codec',
        'Items[].MediaSources[].MediaStreams[].CodecTag',
        'Items[].MediaSources[].MediaStreams[].ColorPrimaries',
        'Items[].MediaSources[].MediaStreams[].ColorSpace',
        'Items[].MediaSources[].MediaStreams[].ColorTransfer',
        'Items[].MediaSources[].MediaStreams[].Comment',
        'Items[].MediaSources[].MediaStreams[].DeliveryUrl',
        'Items[].MediaSources[].MediaStreams[].DisplayTitle',
        'Items[].MediaSources[].MediaStreams[].DvBlSignalCompatibilityId',
        'Items[].MediaSources[].MediaStreams[].DvLevel',
        'Items[].MediaSources[].MediaStreams[].DvProfile',
        'Items[].MediaSources[].MediaStreams[].DvVersionMajor',
        'Items[].MediaSources[].MediaStreams[].DvVersionMinor',
        'Items[].MediaSources[].MediaStreams[].ElPresentFlag',
        'Items[].MediaSources[].MediaStreams[].Hdr10PlusPresentFlag',
        'Items[].MediaSources[].MediaStreams[].Height',
        'Items[].MediaSources[].MediaStreams[].Index',
        'Items[].MediaSources[].MediaStreams[].IsAVC',
        'Items[].MediaSources[].MediaStreams[].IsAnamorphic',
        'Items[].MediaSources[].MediaStreams[].IsDefault',
        'Items[].MediaSources[].MediaStreams[].IsExternal',
        'Items[].MediaSources[].MediaStreams[].IsForced',
        'Items[].MediaSources[].MediaStreams[].IsHearingImpaired',
        'Items[].MediaSources[].MediaStreams[].IsInterlaced',
        'Items[].MediaSources[].MediaStreams[].IsOriginal',
        'Items[].MediaSources[].MediaStreams[].IsTextSubtitleStream',
        'Items[].MediaSources[].MediaStreams[].Language',
        'Items[].MediaSources[].MediaStreams[].Level',
        'Items[].MediaSources[].MediaStreams[].LocalizedDefault',
        'Items[].MediaSources[].MediaStreams[].LocalizedExternal',
        'Items[].MediaSources[].MediaStreams[].LocalizedForced',
        'Items[].MediaSources[].MediaStreams[].LocalizedHearingImpaired',
        'Items[].MediaSources[].MediaStreams[].LocalizedLanguage',
        'Items[].MediaSources[].MediaStreams[].LocalizedOriginal',
        'Items[].MediaSources[].MediaStreams[].LocalizedUndefined',
        'Items[].MediaSources[].MediaStreams[].NalLengthSize',
        'Items[].MediaSources[].MediaStreams[].PixelFormat',
        'Items[].MediaSources[].MediaStreams[].Profile',
        'Items[].MediaSources[].MediaStreams[].RealFrameRate',
        'Items[].MediaSources[].MediaStreams[].RefFrames',
        'Items[].MediaSources[].MediaStreams[].ReferenceFrameRate',
        'Items[].MediaSources[].MediaStreams[].RpuPresentFlag',
        'Items[].MediaSources[].MediaStreams[].SampleRate',
        'Items[].MediaSources[].MediaStreams[].Score',
        'Items[].MediaSources[].MediaStreams[].SupportsExternalStream',
        'Items[].MediaSources[].MediaStreams[].TimeBase',
        'Items[].MediaSources[].MediaStreams[].Title',
        'Items[].MediaSources[].MediaStreams[].Type',
        'Items[].MediaSources[].MediaStreams[].VideoDoViTitle',
        'Items[].MediaSources[].MediaStreams[].VideoRange',
        'Items[].MediaSources[].MediaStreams[].VideoRangeType',
        'Items[].MediaSources[].MediaStreams[].Width',
        'Items[].MediaSources[].Name',
        'Items[].MediaSources[].Path',
        'Items[].MediaSources[].Protocol',
        'Items[].MediaSources[].ReadAtNativeFramerate',
        'Items[].MediaSources[].RequiresClosing',
        'Items[].MediaSources[].RequiresLooping',
        'Items[].MediaSources[].RequiresOpening',
        'Items[].MediaSources[].RunTimeTicks',
        'Items[].MediaSources[].Size',
        'Items[].MediaSources[].SupportsDirectPlay',
        'Items[].MediaSources[].SupportsDirectStream',
        'Items[].MediaSources[].SupportsProbing',
        'Items[].MediaSources[].SupportsTranscoding',
        'Items[].MediaSources[].TranscodingSubProtocol',
        'Items[].MediaSources[].TranscodingUrl',
        'Items[].MediaSources[].Type',
        'Items[].MediaSources[].UseMostCompatibleTranscodingProfile',
        'Items[].MediaSources[].VideoType',
        'Items[].MediaStreams',
        'Items[].MediaStreams[]',
        'Items[].MediaStreams[].AspectRatio',
        'Items[].MediaStreams[].AudioSpatialFormat',
        'Items[].MediaStreams[].AverageFrameRate',
        'Items[].MediaStreams[].BitDepth',
        'Items[].MediaStreams[].BitRate',
        'Items[].MediaStreams[].BlPresentFlag',
        'Items[].MediaStreams[].ChannelLayout',
        'Items[].MediaStreams[].Channels',
        'Items[].MediaStreams[].Codec',
        'Items[].MediaStreams[].CodecTag',
        'Items[].MediaStreams[].ColorPrimaries',
        'Items[].MediaStreams[].ColorSpace',
        'Items[].MediaStreams[].ColorTransfer',
        'Items[].MediaStreams[].Comment',
        'Items[].MediaStreams[].DeliveryUrl',
        'Items[].MediaStreams[].DisplayTitle',
        'Items[].MediaStreams[].DvBlSignalCompatibilityId',
        'Items[].MediaStreams[].DvLevel',
        'Items[].MediaStreams[].DvProfile',
        'Items[].MediaStreams[].DvVersionMajor',
        'Items[].MediaStreams[].DvVersionMinor',
        'Items[].MediaStreams[].ElPresentFlag',
        'Items[].MediaStreams[].Hdr10PlusPresentFlag',
        'Items[].MediaStreams[].Height',
        'Items[].MediaStreams[].Index',
        'Items[].MediaStreams[].IsAVC',
        'Items[].MediaStreams[].IsAnamorphic',
        'Items[].MediaStreams[].IsDefault',
        'Items[].MediaStreams[].IsExternal',
        'Items[].MediaStreams[].IsForced',
        'Items[].MediaStreams[].IsHearingImpaired',
        'Items[].MediaStreams[].IsInterlaced',
        'Items[].MediaStreams[].IsOriginal',
        'Items[].MediaStreams[].IsTextSubtitleStream',
        'Items[].MediaStreams[].Language',
        'Items[].MediaStreams[].Level',
        'Items[].MediaStreams[].LocalizedDefault',
        'Items[].MediaStreams[].LocalizedExternal',
        'Items[].MediaStreams[].LocalizedForced',
        'Items[].MediaStreams[].LocalizedHearingImpaired',
        'Items[].MediaStreams[].LocalizedLanguage',
        'Items[].MediaStreams[].LocalizedOriginal',
        'Items[].MediaStreams[].LocalizedUndefined',
        'Items[].MediaStreams[].NalLengthSize',
        'Items[].MediaStreams[].PixelFormat',
        'Items[].MediaStreams[].Profile',
        'Items[].MediaStreams[].RealFrameRate',
        'Items[].MediaStreams[].RefFrames',
        'Items[].MediaStreams[].ReferenceFrameRate',
        'Items[].MediaStreams[].RpuPresentFlag',
        'Items[].MediaStreams[].SampleRate',
        'Items[].MediaStreams[].Score',
        'Items[].MediaStreams[].SupportsExternalStream',
        'Items[].MediaStreams[].TimeBase',
        'Items[].MediaStreams[].Title',
        'Items[].MediaStreams[].Type',
        'Items[].MediaStreams[].VideoDoViTitle',
        'Items[].MediaStreams[].VideoRange',
        'Items[].MediaStreams[].VideoRangeType',
        'Items[].MediaStreams[].Width',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].OfficialRating',
        'Items[].OriginalLanguage',
        'Items[].OriginalTitle',
        'Items[].Overview',
        'Items[].ParentId',
        'Items[].Path',
        'Items[].People',
        'Items[].People[]',
        'Items[].People[].Id',
        'Items[].People[].Name',
        'Items[].People[].PrimaryImageTag',
        'Items[].People[].Role',
        'Items[].People[].Type',
        'Items[].PlayAccess',
        'Items[].PremiereDate',
        'Items[].PrimaryImageAspectRatio',
        'Items[].ProductionLocations',
        'Items[].ProductionLocations[]',
        'Items[].ProductionYear',
        'Items[].ProviderIds',
        'Items[].RemoteTrailers',
        'Items[].RemoteTrailers[]',
        'Items[].RemoteTrailers[].Name',
        'Items[].RemoteTrailers[].Url',
        'Items[].RunTimeTicks',
        'Items[].ServerId',
        'Items[].SortName',
        'Items[].SpecialFeatureCount',
        'Items[].Studios',
        'Items[].Studios[]',
        'Items[].Studios[].Id',
        'Items[].Studios[].Name',
        'Items[].Taglines',
        'Items[].Taglines[]',
        'Items[].Tags',
        'Items[].Tags[]',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.ItemId',
        'Items[].UserData.Key',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
        'Items[].UserData.PlayedPercentage',
        'Items[].UserData.UnplayedItemCount',
        'Items[].VideoType',
        'Items[].Width',
        'StartIndex',
        'TotalRecordCount',
    )),
    'Users-uid-Items-Person': frozenset((
        'Items',
        'Items[]',
        'Items[].BackdropImageTags',
        'Items[].BackdropImageTags[]',
        'Items[].CanDelete',
        'Items[].CanDownload',
        'Items[].ChannelId',
        'Items[].DateCreated',
        'Items[].DateModified',
        'Items[].DisplayPreferencesId',
        'Items[].EnableMediaSourceDisplay',
        'Items[].EndDate',
        'Items[].Etag',
        'Items[].GenreItems',
        'Items[].GenreItems[]',
        'Items[].Genres',
        'Items[].Genres[]',
        'Items[].Id',
        'Items[].ImageTags',
        'Items[].IsFolder',
        'Items[].LocationType',
        'Items[].LockData',
        'Items[].LockedFields',
        'Items[].LockedFields[]',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].Overview',
        'Items[].ParentId',
        'Items[].People',
        'Items[].People[]',
        'Items[].PlayAccess',
        'Items[].PremiereDate',
        'Items[].PrimaryImageAspectRatio',
        'Items[].ProductionLocations',
        'Items[].ProductionLocations[]',
        'Items[].RemoteTrailers',
        'Items[].RemoteTrailers[]',
        'Items[].ServerId',
        'Items[].SortName',
        'Items[].Studios',
        'Items[].Studios[]',
        'Items[].Taglines',
        'Items[].Taglines[]',
        'Items[].Tags',
        'Items[].Tags[]',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.ItemId',
        'Items[].UserData.Key',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
        'Items[].UserData.PlayedPercentage',
        'Items[].UserData.UnplayedItemCount',
        'StartIndex',
        'TotalRecordCount',
    )),
    'Users-uid-Items-Season': frozenset((
        'Items',
        'Items[]',
        'Items[].BackdropImageTags',
        'Items[].BackdropImageTags[]',
        'Items[].CanDelete',
        'Items[].CanDownload',
        'Items[].ChannelId',
        'Items[].DateCreated',
        'Items[].DateModified',
        'Items[].DisplayPreferencesId',
        'Items[].EnableMediaSourceDisplay',
        'Items[].Etag',
        'Items[].GenreItems',
        'Items[].GenreItems[]',
        'Items[].Genres',
        'Items[].Genres[]',
        'Items[].Id',
        'Items[].IndexNumber',
        'Items[].IsFolder',
        'Items[].LocationType',
        'Items[].LockData',
        'Items[].LockedFields',
        'Items[].LockedFields[]',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].Overview',
        'Items[].ParentBackdropImageTags',
        'Items[].ParentBackdropImageTags[]',
        'Items[].ParentBackdropItemId',
        'Items[].ParentId',
        'Items[].ParentLogoImageTag',
        'Items[].ParentLogoItemId',
        'Items[].ParentPrimaryImageItemId',
        'Items[].ParentPrimaryImageTag',
        'Items[].ParentThumbImageTag',
        'Items[].ParentThumbItemId',
        'Items[].People',
        'Items[].People[]',
        'Items[].People[].Id',
        'Items[].People[].Name',
        'Items[].People[].PrimaryImageTag',
        'Items[].People[].Role',
        'Items[].People[].Type',
        'Items[].PlayAccess',
        'Items[].PremiereDate',
        'Items[].PrimaryImageAspectRatio',
        'Items[].ProductionYear',
        'Items[].RemoteTrailers',
        'Items[].RemoteTrailers[]',
        'Items[].SeriesId',
        'Items[].SeriesName',
        'Items[].SeriesPrimaryImageTag',
        'Items[].ServerId',
        'Items[].SortName',
        'Items[].Studios',
        'Items[].Studios[]',
        'Items[].Taglines',
        'Items[].Taglines[]',
        'Items[].Tags',
        'Items[].Tags[]',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.ItemId',
        'Items[].UserData.Key',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
        'Items[].UserData.PlayedPercentage',
        'Items[].UserData.UnplayedItemCount',
        'StartIndex',
        'TotalRecordCount',
    )),
    'Users-uid-Items-Series': frozenset((
        'Items',
        'Items[]',
        'Items[].AirDays',
        'Items[].AirDays[]',
        'Items[].AirTime',
        'Items[].AirsAfterSeasonNumber',
        'Items[].AirsBeforeEpisodeNumber',
        'Items[].AirsBeforeSeasonNumber',
        'Items[].BackdropImageTags',
        'Items[].BackdropImageTags[]',
        'Items[].CanDelete',
        'Items[].CanDownload',
        'Items[].ChannelId',
        'Items[].ChildCount',
        'Items[].CommunityRating',
        'Items[].DateCreated',
        'Items[].DateLastMediaAdded',
        'Items[].DateModified',
        'Items[].DisplayPreferencesId',
        'Items[].EnableMediaSourceDisplay',
        'Items[].EndDate',
        'Items[].Etag',
        'Items[].GenreItems',
        'Items[].GenreItems[]',
        'Items[].GenreItems[].Id',
        'Items[].GenreItems[].Name',
        'Items[].Genres',
        'Items[].Genres[]',
        'Items[].Id',
        'Items[].ImageTags',
        'Items[].IsFolder',
        'Items[].LocationType',
        'Items[].LockData',
        'Items[].LockedFields',
        'Items[].LockedFields[]',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].OfficialRating',
        'Items[].OriginalLanguage',
        'Items[].OriginalTitle',
        'Items[].Overview',
        'Items[].ParentId',
        'Items[].Path',
        'Items[].People',
        'Items[].People[]',
        'Items[].People[].Id',
        'Items[].People[].Name',
        'Items[].People[].PrimaryImageTag',
        'Items[].People[].Role',
        'Items[].People[].Type',
        'Items[].PlayAccess',
        'Items[].PremiereDate',
        'Items[].PrimaryImageAspectRatio',
        'Items[].ProductionYear',
        'Items[].ProviderIds',
        'Items[].RecursiveItemCount',
        'Items[].RemoteTrailers',
        'Items[].RemoteTrailers[]',
        'Items[].RemoteTrailers[].Name',
        'Items[].RemoteTrailers[].Url',
        'Items[].RunTimeTicks',
        'Items[].SeriesId',
        'Items[].ServerId',
        'Items[].SortName',
        'Items[].Status',
        'Items[].Studios',
        'Items[].Studios[]',
        'Items[].Studios[].Id',
        'Items[].Studios[].Name',
        'Items[].Taglines',
        'Items[].Taglines[]',
        'Items[].Tags',
        'Items[].Tags[]',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.ItemId',
        'Items[].UserData.Key',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
        'Items[].UserData.PlayedPercentage',
        'Items[].UserData.UnplayedItemCount',
        'StartIndex',
        'TotalRecordCount',
    )),
    'Users-uid-Items-id': frozenset((
        'AirDays',
        'AirDays[]',
        'AirTime',
        'AirsAfterSeasonNumber',
        'AirsBeforeEpisodeNumber',
        'AirsBeforeSeasonNumber',
        'BackdropImageTags',
        'BackdropImageTags[]',
        'CanDelete',
        'CanDownload',
        'ChannelId',
        'Chapters',
        'Chapters[]',
        'Chapters[].ImageDateModified',
        'Chapters[].Name',
        'Chapters[].StartPositionTicks',
        'ChildCount',
        'CommunityRating',
        'Container',
        'CriticRating',
        'CumulativeRunTimeTicks',
        'DateCreated',
        'DateLastMediaAdded',
        'DateModified',
        'DisplayOrder',
        'DisplayPreferencesId',
        'EnableMediaSourceDisplay',
        'EndDate',
        'Etag',
        'ExternalUrls',
        'ExternalUrls[]',
        'ExternalUrls[].Name',
        'ExternalUrls[].Url',
        'GenreItems',
        'GenreItems[]',
        'GenreItems[].Id',
        'GenreItems[].Name',
        'Genres',
        'Genres[]',
        'HasSubtitles',
        'Height',
        'Id',
        'ImageTags',
        'IndexNumber',
        'IndexNumberEnd',
        'IsFolder',
        'IsHD',
        'LinkedChildren',
        'LinkedChildren[]',
        'LinkedChildren[].ItemId',
        'LinkedChildren[].Type',
        'LocalTrailerCount',
        'LocationType',
        'LockData',
        'LockedFields',
        'LockedFields[]',
        'MediaSegments',
        'MediaSegments[]',
        'MediaSegments[].EndTicks',
        'MediaSegments[].Id',
        'MediaSegments[].ItemId',
        'MediaSegments[].StartTicks',
        'MediaSegments[].Type',
        'MediaSourceCount',
        'MediaSources',
        'MediaSources[]',
        'MediaSources[].Bitrate',
        'MediaSources[].Container',
        'MediaSources[].DefaultAudioStreamIndex',
        'MediaSources[].DefaultSubtitleStreamIndex',
        'MediaSources[].DirectStreamUrl',
        'MediaSources[].ETag',
        'MediaSources[].Formats',
        'MediaSources[].Formats[]',
        'MediaSources[].GenPtsInput',
        'MediaSources[].HasSegments',
        'MediaSources[].Id',
        'MediaSources[].IgnoreDts',
        'MediaSources[].IgnoreIndex',
        'MediaSources[].IsInfiniteStream',
        'MediaSources[].IsRemote',
        'MediaSources[].MediaAttachments',
        'MediaSources[].MediaAttachments[]',
        'MediaSources[].MediaStreams',
        'MediaSources[].MediaStreams[]',
        'MediaSources[].MediaStreams[].AspectRatio',
        'MediaSources[].MediaStreams[].AudioSpatialFormat',
        'MediaSources[].MediaStreams[].AverageFrameRate',
        'MediaSources[].MediaStreams[].BitDepth',
        'MediaSources[].MediaStreams[].BitRate',
        'MediaSources[].MediaStreams[].BlPresentFlag',
        'MediaSources[].MediaStreams[].ChannelLayout',
        'MediaSources[].MediaStreams[].Channels',
        'MediaSources[].MediaStreams[].Codec',
        'MediaSources[].MediaStreams[].CodecTag',
        'MediaSources[].MediaStreams[].ColorPrimaries',
        'MediaSources[].MediaStreams[].ColorSpace',
        'MediaSources[].MediaStreams[].ColorTransfer',
        'MediaSources[].MediaStreams[].Comment',
        'MediaSources[].MediaStreams[].DeliveryUrl',
        'MediaSources[].MediaStreams[].DisplayTitle',
        'MediaSources[].MediaStreams[].DvBlSignalCompatibilityId',
        'MediaSources[].MediaStreams[].DvLevel',
        'MediaSources[].MediaStreams[].DvProfile',
        'MediaSources[].MediaStreams[].DvVersionMajor',
        'MediaSources[].MediaStreams[].DvVersionMinor',
        'MediaSources[].MediaStreams[].ElPresentFlag',
        'MediaSources[].MediaStreams[].Hdr10PlusPresentFlag',
        'MediaSources[].MediaStreams[].Height',
        'MediaSources[].MediaStreams[].Index',
        'MediaSources[].MediaStreams[].IsAVC',
        'MediaSources[].MediaStreams[].IsAnamorphic',
        'MediaSources[].MediaStreams[].IsDefault',
        'MediaSources[].MediaStreams[].IsExternal',
        'MediaSources[].MediaStreams[].IsForced',
        'MediaSources[].MediaStreams[].IsHearingImpaired',
        'MediaSources[].MediaStreams[].IsInterlaced',
        'MediaSources[].MediaStreams[].IsOriginal',
        'MediaSources[].MediaStreams[].IsTextSubtitleStream',
        'MediaSources[].MediaStreams[].Language',
        'MediaSources[].MediaStreams[].Level',
        'MediaSources[].MediaStreams[].LocalizedDefault',
        'MediaSources[].MediaStreams[].LocalizedExternal',
        'MediaSources[].MediaStreams[].LocalizedForced',
        'MediaSources[].MediaStreams[].LocalizedHearingImpaired',
        'MediaSources[].MediaStreams[].LocalizedLanguage',
        'MediaSources[].MediaStreams[].LocalizedOriginal',
        'MediaSources[].MediaStreams[].LocalizedUndefined',
        'MediaSources[].MediaStreams[].NalLengthSize',
        'MediaSources[].MediaStreams[].PixelFormat',
        'MediaSources[].MediaStreams[].Profile',
        'MediaSources[].MediaStreams[].RealFrameRate',
        'MediaSources[].MediaStreams[].RefFrames',
        'MediaSources[].MediaStreams[].ReferenceFrameRate',
        'MediaSources[].MediaStreams[].RpuPresentFlag',
        'MediaSources[].MediaStreams[].SampleRate',
        'MediaSources[].MediaStreams[].Score',
        'MediaSources[].MediaStreams[].SupportsExternalStream',
        'MediaSources[].MediaStreams[].TimeBase',
        'MediaSources[].MediaStreams[].Title',
        'MediaSources[].MediaStreams[].Type',
        'MediaSources[].MediaStreams[].VideoDoViTitle',
        'MediaSources[].MediaStreams[].VideoRange',
        'MediaSources[].MediaStreams[].VideoRangeType',
        'MediaSources[].MediaStreams[].Width',
        'MediaSources[].Name',
        'MediaSources[].Path',
        'MediaSources[].Protocol',
        'MediaSources[].ReadAtNativeFramerate',
        'MediaSources[].RequiresClosing',
        'MediaSources[].RequiresLooping',
        'MediaSources[].RequiresOpening',
        'MediaSources[].RunTimeTicks',
        'MediaSources[].Size',
        'MediaSources[].SupportsDirectPlay',
        'MediaSources[].SupportsDirectStream',
        'MediaSources[].SupportsProbing',
        'MediaSources[].SupportsTranscoding',
        'MediaSources[].TranscodingSubProtocol',
        'MediaSources[].TranscodingUrl',
        'MediaSources[].Type',
        'MediaSources[].UseMostCompatibleTranscodingProfile',
        'MediaSources[].VideoType',
        'MediaStreams',
        'MediaStreams[]',
        'MediaStreams[].AspectRatio',
        'MediaStreams[].AudioSpatialFormat',
        'MediaStreams[].AverageFrameRate',
        'MediaStreams[].BitDepth',
        'MediaStreams[].BitRate',
        'MediaStreams[].BlPresentFlag',
        'MediaStreams[].ChannelLayout',
        'MediaStreams[].Channels',
        'MediaStreams[].Codec',
        'MediaStreams[].CodecTag',
        'MediaStreams[].ColorPrimaries',
        'MediaStreams[].ColorSpace',
        'MediaStreams[].ColorTransfer',
        'MediaStreams[].Comment',
        'MediaStreams[].DeliveryUrl',
        'MediaStreams[].DisplayTitle',
        'MediaStreams[].DvBlSignalCompatibilityId',
        'MediaStreams[].DvLevel',
        'MediaStreams[].DvProfile',
        'MediaStreams[].DvVersionMajor',
        'MediaStreams[].DvVersionMinor',
        'MediaStreams[].ElPresentFlag',
        'MediaStreams[].Hdr10PlusPresentFlag',
        'MediaStreams[].Height',
        'MediaStreams[].Index',
        'MediaStreams[].IsAVC',
        'MediaStreams[].IsAnamorphic',
        'MediaStreams[].IsDefault',
        'MediaStreams[].IsExternal',
        'MediaStreams[].IsForced',
        'MediaStreams[].IsHearingImpaired',
        'MediaStreams[].IsInterlaced',
        'MediaStreams[].IsOriginal',
        'MediaStreams[].IsTextSubtitleStream',
        'MediaStreams[].Language',
        'MediaStreams[].Level',
        'MediaStreams[].LocalizedDefault',
        'MediaStreams[].LocalizedExternal',
        'MediaStreams[].LocalizedForced',
        'MediaStreams[].LocalizedHearingImpaired',
        'MediaStreams[].LocalizedLanguage',
        'MediaStreams[].LocalizedOriginal',
        'MediaStreams[].LocalizedUndefined',
        'MediaStreams[].NalLengthSize',
        'MediaStreams[].PixelFormat',
        'MediaStreams[].Profile',
        'MediaStreams[].RealFrameRate',
        'MediaStreams[].RefFrames',
        'MediaStreams[].ReferenceFrameRate',
        'MediaStreams[].RpuPresentFlag',
        'MediaStreams[].SampleRate',
        'MediaStreams[].Score',
        'MediaStreams[].SupportsExternalStream',
        'MediaStreams[].TimeBase',
        'MediaStreams[].Title',
        'MediaStreams[].Type',
        'MediaStreams[].VideoDoViTitle',
        'MediaStreams[].VideoRange',
        'MediaStreams[].VideoRangeType',
        'MediaStreams[].Width',
        'MediaType',
        'Name',
        'OfficialRating',
        'OriginalLanguage',
        'OriginalTitle',
        'Overview',
        'ParentBackdropImageTags',
        'ParentBackdropImageTags[]',
        'ParentBackdropItemId',
        'ParentId',
        'ParentIndexNumber',
        'ParentLogoImageTag',
        'ParentLogoItemId',
        'ParentPrimaryImageItemId',
        'ParentPrimaryImageTag',
        'ParentThumbImageTag',
        'ParentThumbItemId',
        'Path',
        'People',
        'People[]',
        'People[].Id',
        'People[].Name',
        'People[].PrimaryImageTag',
        'People[].Role',
        'People[].Type',
        'PlayAccess',
        'PremiereDate',
        'PrimaryImageAspectRatio',
        'ProductionLocations',
        'ProductionLocations[]',
        'ProductionYear',
        'ProviderIds',
        'RecursiveItemCount',
        'RemoteTrailers',
        'RemoteTrailers[]',
        'RemoteTrailers[].Name',
        'RemoteTrailers[].Url',
        'RunTimeTicks',
        'SeasonId',
        'SeasonName',
        'SeriesId',
        'SeriesName',
        'SeriesPrimaryImageTag',
        'SeriesStudio',
        'ServerId',
        'SortName',
        'SpecialFeatureCount',
        'Status',
        'Studios',
        'Studios[]',
        'Studios[].Id',
        'Studios[].Name',
        'Taglines',
        'Taglines[]',
        'Tags',
        'Tags[]',
        'Type',
        'UserData',
        'UserData.IsFavorite',
        'UserData.ItemId',
        'UserData.Key',
        'UserData.LastPlayedDate',
        'UserData.PlayCount',
        'UserData.PlaybackPositionTicks',
        'UserData.Played',
        'UserData.PlayedPercentage',
        'UserData.UnplayedItemCount',
        'VideoType',
        'Width',
    )),

}


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--out", help="directory for <endpoint>.json shape files")
    parser.add_argument("--emit-schema", action="store_true",
                        help="authoring mode: print the SCHEMA block from the fake")
    args = parser.parse_args(argv)
    if args.emit_schema:
        _emit_schema()
        return 0
    if not args.out:
        parser.error("--out is required unless --emit-schema is given")
    return run_capture(args.out)


if __name__ == "__main__":
    raise SystemExit(main())
