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

* **static schema field names** (``Name``, ``UserData``, ``MediaSources``…) —
  these are the modeled surface and pass through unchanged; and
* **dynamic data keys** — e.g. ``UserItemDataMap`` is keyed by *user id*,
  ``ProviderIds`` by provider name, ``ImageTags``/``ImageBlurHashes`` by image
  type/tag.  Those keys are VALUES and must never reach the output.

The rule implemented here (and documented in the task as "static schema field
names pass through, everything else is scrubbed"):

1. ``SCHEMA`` maps every endpoint file to the set of static key-paths the
   harness models for it (derived from the fake's own responses — the surface
   the harness claims to emulate — regenerate with ``--emit-schema``).
   While walking a response, a dict key passes through only if its full
   key-path is in that file's ``SCHEMA``; EVERY other key (dynamic keys *and*
   fields outside the modeled surface) is rewritten to the placeholder
   ``<key>``.  Children of a scrubbed key are scrubbed transitively because
   their paths contain the placeholder and can no longer match ``SCHEMA``.
2. ``DYNAMIC_MAPS`` (``ProviderIds``, ``ImageTags``, ``ImageBlurHashes``,
   ``UserItemDataMap``, ``RequiredHttpHeaders``) are keyed by data BY RULE, so
   their keys are always rewritten to ``<key>`` even if a schema entry existed
   — a hard guard for the value-as-key vector.

Because the placeholder participates in paths (``UserItemDataMap.<key>:str``),
the structural shape survives while no real key/value can.

Leak prevention (asserted before any file is written)
----------------------------------------------------
While capturing, every scalar value and every dict key seen (ids, titles,
names, media file paths, …) plus the API token, the user id and the server
hostname are collected into a denylist.  Before writing, every output line is
checked:

* **grammar**: each line must match ``path:type`` where every path segment is a
  schema word, ``<key>`` or ``[]`` and the type is one of the six type names —
  structurally impossible to carry a value;
* **secrets** (token / user id / hostname, any length >= 4): must not appear as
  a substring of any line;
* **long values** (>= 12 chars: titles, paths, GUIDs, urls): must not appear as
  a substring of any line;
* **short values** (3..11 chars): must not appear as a whole path segment.

Before scanning, denylist entries that are part of the schema vocabulary
(schema words, type names, ``<key>``) or substrings of it are exempted: such a
string is indistinguishable from the schema itself and can only ever appear
inside a sanctioned schema word — it is not a leak channel (the key filter
above is what governs keys).  Any hit aborts loudly (exit 1) before anything is
written.  After each file is written it is re-read and re-checked against the
same denylist, so the *serialized* output is verified too.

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
#: normalized to ``<key>`` regardless of SCHEMA.
DYNAMIC_MAPS = frozenset(
    {"ProviderIds", "ImageTags", "ImageBlurHashes", "UserItemDataMap", "RequiredHttpHeaders"}
)


def _cat(prefix: str, key: str) -> str:
    return f"{prefix}.{key}" if prefix else key


def shape(value, prefix="", allowed=None) -> set:
    """Brief contract (Task 16 Step 1) + dynamic-key normalization.

    Returns the set of ``"<json.path>:<type>"`` strings for ``value``.  With
    ``allowed=None`` this is the brief's verbatim recursion.  With ``allowed``
    (the endpoint's SCHEMA path set) every dict key whose key-path is not in
    ``allowed`` — and every key under a :data:`DYNAMIC_MAPS` field — is
    rewritten to the ``<key>`` placeholder before its path is recorded, so no
    dynamic key or out-of-surface field name can survive into the output.
    """
    out = set()
    if isinstance(value, dict):
        for k, v in value.items():
            key_path = _cat(prefix, k)
            last = prefix.rsplit(".", 1)[-1].removesuffix("[]")
            dynamic = last in DYNAMIC_MAPS
            if dynamic or (allowed is not None and key_path not in allowed):
                key = DYN
            else:
                key = k
            out |= shape(v, _cat(prefix, key), allowed)
    elif isinstance(value, list):
        out.add(f"{prefix}[]:array")
        for v in value:
            out |= shape(v, f"{prefix}[]", allowed)
    else:
        out.add(f"{prefix}:{type(value).__name__}")
    return out


def key_paths(value, prefix="") -> set:
    """Every dict-key path and list-marker path in ``value`` (schema mining)."""
    out = set()
    if isinstance(value, dict):
        for k, v in value.items():
            last = prefix.rsplit(".", 1)[-1].removesuffix("[]")
            if last in DYNAMIC_MAPS:
                continue  # value-as-key level: keys are data, never schema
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


def collect_shapes(base: str, token: str, ctx: dict, for_fake: bool, prime_hook=None) -> dict:
    """Run every probe and return ``{file: shape entries}`` (no leak checks).

    ``for_fake=True`` uses each probe's fake-side mapping (``Probe.for_fake``);
    ``prime_hook`` (called before the KodiSyncQueue probe) lets the caller stage
    the fake's consume-once delta.
    """
    files: dict = {}
    for probe in build_probes(ctx):
        if probe.prime_fake and prime_hook is not None:
            prime_hook()
        target = probe.for_fake() if for_fake else probe
        resp = request(base, token, target)
        allowed = SCHEMA.get(probe.file)
        if allowed is None:
            raise CaptureError(f"no SCHEMA entry for {probe.file}")
        files.setdefault(probe.file, set()).update(shape(resp, allowed=allowed))
    return files


def _prime_fake(fake) -> None:
    """Give the fake's consume-once KodiSyncQueue delta non-empty Items and
    ItemsRemoved entries so its response shape matches the real server's
    live delta window (a fresh fake has an empty pending delta)."""
    fake.library.mutate("add_item", item={
        "Id": "jf-parity-probe", "Type": "Movie", "MediaType": "Video", "Name": "JF Parity Probe",
    })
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

#: Fixed, fabricated watermark for the KodiSyncQueue delta probe (a value from
#: this script, not from the server).
KODI_LAST_UPDATE = "2020-01-01T00:00:00.0000000Z"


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
        "Jellyfin.Plugin.KodiSyncQueue-uid-GetItems", "GET",
        f"/Jellyfin.Plugin.KodiSyncQueue/{uid}/GetItems",
        [("LastUpdateDT", KODI_LAST_UPDATE)],
        prime_fake=True,
    ))
    return probes


# ------------------------------------------------------------- discovery

class CaptureError(RuntimeError):
    pass


def request(base: str, token: str, probe: Probe):
    """Send one probe and return the parsed JSON.  Errors never include the
    URL (ids live in URLs) — only the endpoint file name and HTTP status."""
    url = base + probe.path
    if probe.query:
        url += "?" + urllib.parse.urlencode(probe.query)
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
        with urllib.request.urlopen(req, timeout=60) as resp:
            return json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        raise CaptureError(f"{probe.file}: HTTP {exc.code}") from None
    except (urllib.error.URLError, TimeoutError, json.JSONDecodeError) as exc:
        raise CaptureError(f"{probe.file}: {type(exc).__name__}") from None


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

    def ids_of(item_type: str, limit: int) -> list:
        probe = Probe(
            "_discover", "GET", f"/Users/{user_id}/Items",
            [("Recursive", "true"), ("IncludeItemTypes", item_type), ("StartIndex", "0"),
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

    segmented_episode = ""
    for ep in episodes[:6]:
        probe = Probe("_discover", "GET", f"/MediaSegments/{ep}")
        resp = request(base, token, probe)
        items = resp if isinstance(resp, list) else (resp or {}).get("Items")
        if items:
            segmented_episode = ep
            break

    return {
        "uid": user_id,
        "movies": movies,
        "series": series,
        "seasons": seasons,
        "episodes": episodes,
        "boxsets": boxsets,
        "series_episode": series_episode,
        "segmented_episode": segmented_episode,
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
    """Every scalar value and every dict key seen (the leak denylist)."""
    if isinstance(value, dict):
        for k, v in value.items():
            out.add(str(k))
            collect_strings(v, out)
    elif isinstance(value, list):
        for v in value:
            collect_strings(v, out)
    elif isinstance(value, str):
        out.add(value)
    elif isinstance(value, (int, float)) and not isinstance(value, bool):
        out.add(str(value))
    return out


def _segments(entry: str) -> list:
    path = entry.rsplit(":", 1)[0]
    return [seg.removesuffix("[]") for seg in path.split(".")]


def assert_no_leaks(files: dict, denylist: set, secrets: set, schema_segments: set) -> None:
    """Assert no denylist entry survives into any output line.  Fails loudly.

    Tiers (documented in the module docstring): grammar, secret substrings,
    long-value substrings, short-value whole-segment matches.  Denylist entries
    that are part of the schema vocabulary (schema words, type names, the
    ``<key>`` placeholder) are exempted first: such a string is indistinguishable
    from the schema itself and can only ever appear inside a sanctioned schema
    word — it is not a leak channel (the key filter above is what governs keys).
    """
    problems = []
    vocab = set(schema_segments) | set(TYPE_NAMES) | {DYN, "[]"}
    for seg in sorted(vocab):
        if seg != DYN and not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*|\[\]", seg):
            problems.append(f"schema vocabulary segment is not a field name: {_redacted(seg, denylist | secrets)}")
    denylist = {v for v in denylist if not any(v in w for w in vocab)}
    needles = denylist | set(secrets)
    for name in sorted(files):
        for entry in sorted(files[name]):
            if not _ENTRY_RE.match(entry):
                problems.append(f"{name}: bad grammar: {_redacted(entry, needles)}")
                continue
            for secret in sorted(secrets):
                if len(secret) >= _MIN_SECRET_LEN and secret in entry:
                    problems.append(f"{name}: secret material in line: {_redacted(entry, needles)}")
            for value in denylist:
                if len(value) < _MIN_VALUE_LEN:
                    continue
                if len(value) >= _MIN_SUBSTRING_LEN:
                    if value in entry:
                        problems.append(f"{name}: value (len {len(value)}) appears in {_redacted(entry, needles)}")
                elif value in _segments(entry):
                    problems.append(f"{name}: value (len {len(value)}) used as key in {_redacted(entry, needles)}")
    if problems:
        for line in problems[:50]:
            print(f"LEAK: {line}", file=sys.stderr)
        raise SystemExit(f"leak assertion failed: {len(problems)} problem(s); nothing written")


def named(entries) -> set:
    """Schema-named entries (no ``<key>`` placeholders) — the comparable surface.

    Placeholder entries are excluded from parity diffs BY DESIGN: a ``<key>``
    collapses many distinct dynamic keys/out-of-surface fields into one token,
    so it is a structural marker, not a comparable identifier.  The denylist
    and grammar assertions above govern them instead.
    """
    return {e for e in entries if DYN not in e}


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
    denylist: set = set()
    secrets = {token, host, ctx["uid"]}
    files: dict = {}
    schema_segments: set = {
        seg.removesuffix("[]") or "[]"
        for paths in SCHEMA.values()
        for path in paths
        for seg in path.split(".")
    }
    for probe in build_probes(ctx):
        resp = request(base, token, probe)
        collect_strings(resp, denylist)
        allowed = SCHEMA.get(probe.file)
        if allowed is None:
            raise SystemExit(f"no SCHEMA entry for {probe.file}")
        files.setdefault(probe.file, set()).update(shape(resp, allowed=allowed))

    assert_no_leaks(files, denylist, secrets, schema_segments)

    os.makedirs(out_dir, exist_ok=True)
    for name in sorted(files):
        path = os.path.join(out_dir, f"{name}.json")
        with open(path, "w", encoding="utf-8") as fh:
            json.dump(sorted(files[name]), fh, indent=1)
            fh.write("\n")
        # Post-write re-read: verify the file exactly as serialized (defends
        # against any write-path slip), then report only counts — never names.
        written = set(json.loads(open(path, encoding="utf-8").read()))
        assert_no_leaks({name: written}, denylist, secrets, schema_segments)
        scrubbed = sum(1 for e in written if DYN in e)
        print(f"wrote {name}.json ({len(written)} entries, {scrubbed} scrubbed)")
    return 0


SCHEMA: dict = {
    # Generated by `python3 e2e/parity/capture_shapes.py --emit-schema` from the
    # fake's own responses (the per-endpoint modeled surface).  Static key-paths
    # only — schema field names, never values.  Regenerate after fake changes.
    'Items-id-PlaybackInfo': frozenset((
        'MediaSources',
        'MediaSources[]',
        'MediaSources[].Bitrate',
        'MediaSources[].Container',
        'MediaSources[].DirectStreamUrl',
        'MediaSources[].Id',
        'MediaSources[].MediaAttachments',
        'MediaSources[].MediaAttachments[]',
        'MediaSources[].MediaStreams',
        'MediaSources[].MediaStreams[]',
        'MediaSources[].MediaStreams[].AspectRatio',
        'MediaSources[].MediaStreams[].Channels',
        'MediaSources[].MediaStreams[].Codec',
        'MediaSources[].MediaStreams[].Height',
        'MediaSources[].MediaStreams[].Index',
        'MediaSources[].MediaStreams[].IsExternal',
        'MediaSources[].MediaStreams[].IsTextSubtitleStream',
        'MediaSources[].MediaStreams[].Language',
        'MediaSources[].MediaStreams[].SupportsExternalStream',
        'MediaSources[].MediaStreams[].Type',
        'MediaSources[].MediaStreams[].VideoRangeType',
        'MediaSources[].MediaStreams[].Width',
        'MediaSources[].Name',
        'MediaSources[].Path',
        'MediaSources[].RunTimeTicks',
        'MediaSources[].Size',
        'MediaSources[].SupportsDirectPlay',
        'MediaSources[].SupportsDirectStream',
        'MediaSources[].SupportsTranscoding',
        'MediaSources[].TranscodingUrl',
        'PlaySessionId',
    )),
    'Jellyfin.Plugin.KodiSyncQueue-uid-GetItems': frozenset((
        'Items',
        'ItemsRemoved',
        'ItemsRemoved[]',
        'Items[]',
        'Items[].ItemId',
        'Items[].ItemType',
        'Items[].Type',
        'LastUpdateDT',
    )),
    'MediaSegments-id': frozenset((
        'Items',
        'Items[]',
        'Items[].EndTicks',
        'Items[].Id',
        'Items[].ItemId',
        'Items[].StartTicks',
        'Items[].Type',
    )),
    'Persons': frozenset((
        'Items',
        'Items[]',
        'Items[].DateModified',
        'Items[].Id',
        'Items[].ImageTags',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].Overview',
        'Items[].SortName',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
    )),
    'Shows-NextUp': frozenset((
        'Items',
        'Items[]',
        'Items[].DateCreated',
        'Items[].DateModified',
        'Items[].Id',
        'Items[].IndexNumber',
        'Items[].MediaSourceCount',
        'Items[].MediaSources',
        'Items[].MediaSources[]',
        'Items[].MediaSources[].Bitrate',
        'Items[].MediaSources[].Container',
        'Items[].MediaSources[].DirectStreamUrl',
        'Items[].MediaSources[].Id',
        'Items[].MediaSources[].MediaAttachments',
        'Items[].MediaSources[].MediaAttachments[]',
        'Items[].MediaSources[].MediaStreams',
        'Items[].MediaSources[].MediaStreams[]',
        'Items[].MediaSources[].MediaStreams[].AspectRatio',
        'Items[].MediaSources[].MediaStreams[].Channels',
        'Items[].MediaSources[].MediaStreams[].Codec',
        'Items[].MediaSources[].MediaStreams[].Height',
        'Items[].MediaSources[].MediaStreams[].Index',
        'Items[].MediaSources[].MediaStreams[].IsExternal',
        'Items[].MediaSources[].MediaStreams[].IsTextSubtitleStream',
        'Items[].MediaSources[].MediaStreams[].Language',
        'Items[].MediaSources[].MediaStreams[].SupportsExternalStream',
        'Items[].MediaSources[].MediaStreams[].Type',
        'Items[].MediaSources[].MediaStreams[].VideoRangeType',
        'Items[].MediaSources[].MediaStreams[].Width',
        'Items[].MediaSources[].Name',
        'Items[].MediaSources[].Path',
        'Items[].MediaSources[].RunTimeTicks',
        'Items[].MediaSources[].Size',
        'Items[].MediaSources[].SupportsDirectPlay',
        'Items[].MediaSources[].SupportsDirectStream',
        'Items[].MediaSources[].SupportsTranscoding',
        'Items[].MediaSources[].TranscodingUrl',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].Overview',
        'Items[].ParentId',
        'Items[].ParentIndexNumber',
        'Items[].Path',
        'Items[].PremiereDate',
        'Items[].RunTimeTicks',
        'Items[].SeasonId',
        'Items[].SeriesId',
        'Items[].SeriesName',
        'Items[].SortName',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
    )),
    'Shows-seriesId-Episodes': frozenset((
        'Items',
        'Items[]',
        'Items[].DateCreated',
        'Items[].DateModified',
        'Items[].Id',
        'Items[].ImageTags',
        'Items[].IndexNumber',
        'Items[].IsMissing',
        'Items[].IsVirtualUnaired',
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
        'Items[].MediaSources[].DirectStreamUrl',
        'Items[].MediaSources[].Id',
        'Items[].MediaSources[].MediaAttachments',
        'Items[].MediaSources[].MediaAttachments[]',
        'Items[].MediaSources[].MediaStreams',
        'Items[].MediaSources[].MediaStreams[]',
        'Items[].MediaSources[].MediaStreams[].AspectRatio',
        'Items[].MediaSources[].MediaStreams[].Channels',
        'Items[].MediaSources[].MediaStreams[].Codec',
        'Items[].MediaSources[].MediaStreams[].Height',
        'Items[].MediaSources[].MediaStreams[].Index',
        'Items[].MediaSources[].MediaStreams[].IsExternal',
        'Items[].MediaSources[].MediaStreams[].IsTextSubtitleStream',
        'Items[].MediaSources[].MediaStreams[].Language',
        'Items[].MediaSources[].MediaStreams[].SupportsExternalStream',
        'Items[].MediaSources[].MediaStreams[].Type',
        'Items[].MediaSources[].MediaStreams[].VideoRangeType',
        'Items[].MediaSources[].MediaStreams[].Width',
        'Items[].MediaSources[].Name',
        'Items[].MediaSources[].Path',
        'Items[].MediaSources[].RunTimeTicks',
        'Items[].MediaSources[].Size',
        'Items[].MediaSources[].SupportsDirectPlay',
        'Items[].MediaSources[].SupportsDirectStream',
        'Items[].MediaSources[].SupportsTranscoding',
        'Items[].MediaSources[].TranscodingUrl',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].Overview',
        'Items[].ParentId',
        'Items[].ParentIndexNumber',
        'Items[].Path',
        'Items[].PremiereDate',
        'Items[].RunTimeTicks',
        'Items[].SeasonId',
        'Items[].SeriesId',
        'Items[].SeriesName',
        'Items[].SortName',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
    )),
    'Shows-seriesId-Episodes-AdjacentTo': frozenset((
        'Items',
        'Items[]',
        'Items[].DateCreated',
        'Items[].DateModified',
        'Items[].Id',
        'Items[].ImageTags',
        'Items[].IndexNumber',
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
        'Items[].MediaSources[].DirectStreamUrl',
        'Items[].MediaSources[].Id',
        'Items[].MediaSources[].MediaAttachments',
        'Items[].MediaSources[].MediaAttachments[]',
        'Items[].MediaSources[].MediaStreams',
        'Items[].MediaSources[].MediaStreams[]',
        'Items[].MediaSources[].MediaStreams[].AspectRatio',
        'Items[].MediaSources[].MediaStreams[].Channels',
        'Items[].MediaSources[].MediaStreams[].Codec',
        'Items[].MediaSources[].MediaStreams[].Height',
        'Items[].MediaSources[].MediaStreams[].Index',
        'Items[].MediaSources[].MediaStreams[].IsExternal',
        'Items[].MediaSources[].MediaStreams[].IsTextSubtitleStream',
        'Items[].MediaSources[].MediaStreams[].Language',
        'Items[].MediaSources[].MediaStreams[].SupportsExternalStream',
        'Items[].MediaSources[].MediaStreams[].Type',
        'Items[].MediaSources[].MediaStreams[].VideoRangeType',
        'Items[].MediaSources[].MediaStreams[].Width',
        'Items[].MediaSources[].Name',
        'Items[].MediaSources[].Path',
        'Items[].MediaSources[].RunTimeTicks',
        'Items[].MediaSources[].Size',
        'Items[].MediaSources[].SupportsDirectPlay',
        'Items[].MediaSources[].SupportsDirectStream',
        'Items[].MediaSources[].SupportsTranscoding',
        'Items[].MediaSources[].TranscodingUrl',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].Overview',
        'Items[].ParentId',
        'Items[].ParentIndexNumber',
        'Items[].Path',
        'Items[].PremiereDate',
        'Items[].RunTimeTicks',
        'Items[].SeasonId',
        'Items[].SeriesId',
        'Items[].SeriesName',
        'Items[].SortName',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
    )),
    'System-Info-Public': frozenset((
        'Id',
        'Version',
    )),
    'UserItems-Resume': frozenset((
        'Items',
        'Items[]',
        'Items[].CommunityRating',
        'Items[].DateCreated',
        'Items[].DateModified',
        'Items[].Genres',
        'Items[].Genres[]',
        'Items[].Id',
        'Items[].ImageTags',
        'Items[].IndexNumber',
        'Items[].MediaSourceCount',
        'Items[].MediaSources',
        'Items[].MediaSources[]',
        'Items[].MediaSources[].Bitrate',
        'Items[].MediaSources[].Container',
        'Items[].MediaSources[].DirectStreamUrl',
        'Items[].MediaSources[].Id',
        'Items[].MediaSources[].MediaAttachments',
        'Items[].MediaSources[].MediaAttachments[]',
        'Items[].MediaSources[].MediaStreams',
        'Items[].MediaSources[].MediaStreams[]',
        'Items[].MediaSources[].MediaStreams[].AspectRatio',
        'Items[].MediaSources[].MediaStreams[].Channels',
        'Items[].MediaSources[].MediaStreams[].Codec',
        'Items[].MediaSources[].MediaStreams[].Height',
        'Items[].MediaSources[].MediaStreams[].Index',
        'Items[].MediaSources[].MediaStreams[].IsExternal',
        'Items[].MediaSources[].MediaStreams[].IsTextSubtitleStream',
        'Items[].MediaSources[].MediaStreams[].Language',
        'Items[].MediaSources[].MediaStreams[].SupportsExternalStream',
        'Items[].MediaSources[].MediaStreams[].Type',
        'Items[].MediaSources[].MediaStreams[].VideoRangeType',
        'Items[].MediaSources[].MediaStreams[].Width',
        'Items[].MediaSources[].Name',
        'Items[].MediaSources[].Path',
        'Items[].MediaSources[].RunTimeTicks',
        'Items[].MediaSources[].Size',
        'Items[].MediaSources[].SupportsDirectPlay',
        'Items[].MediaSources[].SupportsDirectStream',
        'Items[].MediaSources[].SupportsTranscoding',
        'Items[].MediaSources[].TranscodingUrl',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].OfficialRating',
        'Items[].Overview',
        'Items[].ParentId',
        'Items[].ParentIndexNumber',
        'Items[].Path',
        'Items[].People',
        'Items[].People[]',
        'Items[].People[].Id',
        'Items[].People[].Name',
        'Items[].People[].Role',
        'Items[].People[].Type',
        'Items[].PremiereDate',
        'Items[].ProductionYear',
        'Items[].ProviderIds',
        'Items[].RunTimeTicks',
        'Items[].SeasonId',
        'Items[].SeriesId',
        'Items[].SeriesName',
        'Items[].SortName',
        'Items[].Studios',
        'Items[].Studios[]',
        'Items[].Studios[].Name',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
    )),
    'Users-uid-Items-BoxSet': frozenset((
        'Items',
        'Items[]',
        'Items[].DateCreated',
        'Items[].DateModified',
        'Items[].Id',
        'Items[].ImageTags',
        'Items[].LinkedChildren',
        'Items[].LinkedChildren[]',
        'Items[].LinkedChildren[].ItemId',
        'Items[].LinkedChildren[].Type',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].Overview',
        'Items[].SortName',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
        'TotalRecordCount',
    )),
    'Users-uid-Items-Episode': frozenset((
        'Items',
        'Items[]',
        'Items[].DateCreated',
        'Items[].DateModified',
        'Items[].Id',
        'Items[].ImageTags',
        'Items[].IndexNumber',
        'Items[].IsMissing',
        'Items[].IsVirtualUnaired',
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
        'Items[].MediaSources[].DirectStreamUrl',
        'Items[].MediaSources[].Id',
        'Items[].MediaSources[].MediaAttachments',
        'Items[].MediaSources[].MediaAttachments[]',
        'Items[].MediaSources[].MediaStreams',
        'Items[].MediaSources[].MediaStreams[]',
        'Items[].MediaSources[].MediaStreams[].AspectRatio',
        'Items[].MediaSources[].MediaStreams[].Channels',
        'Items[].MediaSources[].MediaStreams[].Codec',
        'Items[].MediaSources[].MediaStreams[].Height',
        'Items[].MediaSources[].MediaStreams[].Index',
        'Items[].MediaSources[].MediaStreams[].IsExternal',
        'Items[].MediaSources[].MediaStreams[].IsTextSubtitleStream',
        'Items[].MediaSources[].MediaStreams[].Language',
        'Items[].MediaSources[].MediaStreams[].SupportsExternalStream',
        'Items[].MediaSources[].MediaStreams[].Type',
        'Items[].MediaSources[].MediaStreams[].VideoRangeType',
        'Items[].MediaSources[].MediaStreams[].Width',
        'Items[].MediaSources[].Name',
        'Items[].MediaSources[].Path',
        'Items[].MediaSources[].RunTimeTicks',
        'Items[].MediaSources[].Size',
        'Items[].MediaSources[].SupportsDirectPlay',
        'Items[].MediaSources[].SupportsDirectStream',
        'Items[].MediaSources[].SupportsTranscoding',
        'Items[].MediaSources[].TranscodingUrl',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].Overview',
        'Items[].ParentId',
        'Items[].ParentIndexNumber',
        'Items[].Path',
        'Items[].PremiereDate',
        'Items[].RunTimeTicks',
        'Items[].SeasonId',
        'Items[].SeriesId',
        'Items[].SeriesName',
        'Items[].SortName',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
        'TotalRecordCount',
    )),
    'Users-uid-Items-Latest-Episode': frozenset((
        '[]',
        '[].DateCreated',
        '[].DateModified',
        '[].Id',
        '[].ImageTags',
        '[].IndexNumber',
        '[].IsMissing',
        '[].IsVirtualUnaired',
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
        '[].MediaSources[].DirectStreamUrl',
        '[].MediaSources[].Id',
        '[].MediaSources[].MediaAttachments',
        '[].MediaSources[].MediaAttachments[]',
        '[].MediaSources[].MediaStreams',
        '[].MediaSources[].MediaStreams[]',
        '[].MediaSources[].MediaStreams[].AspectRatio',
        '[].MediaSources[].MediaStreams[].Channels',
        '[].MediaSources[].MediaStreams[].Codec',
        '[].MediaSources[].MediaStreams[].Height',
        '[].MediaSources[].MediaStreams[].Index',
        '[].MediaSources[].MediaStreams[].IsExternal',
        '[].MediaSources[].MediaStreams[].IsTextSubtitleStream',
        '[].MediaSources[].MediaStreams[].Language',
        '[].MediaSources[].MediaStreams[].SupportsExternalStream',
        '[].MediaSources[].MediaStreams[].Type',
        '[].MediaSources[].MediaStreams[].VideoRangeType',
        '[].MediaSources[].MediaStreams[].Width',
        '[].MediaSources[].Name',
        '[].MediaSources[].Path',
        '[].MediaSources[].RunTimeTicks',
        '[].MediaSources[].Size',
        '[].MediaSources[].SupportsDirectPlay',
        '[].MediaSources[].SupportsDirectStream',
        '[].MediaSources[].SupportsTranscoding',
        '[].MediaSources[].TranscodingUrl',
        '[].MediaType',
        '[].Name',
        '[].Overview',
        '[].ParentId',
        '[].ParentIndexNumber',
        '[].Path',
        '[].PremiereDate',
        '[].RunTimeTicks',
        '[].SeasonId',
        '[].SeriesId',
        '[].SeriesName',
        '[].SortName',
        '[].Type',
        '[].UserData',
        '[].UserData.IsFavorite',
        '[].UserData.LastPlayedDate',
        '[].UserData.PlayCount',
        '[].UserData.PlaybackPositionTicks',
        '[].UserData.Played',
    )),
    'Users-uid-Items-Latest-Movie': frozenset((
        '[]',
        '[].BackdropImageTags',
        '[].BackdropImageTags[]',
        '[].CommunityRating',
        '[].DateCreated',
        '[].DateModified',
        '[].Genres',
        '[].Genres[]',
        '[].Id',
        '[].ImageTags',
        '[].MediaSourceCount',
        '[].MediaSources',
        '[].MediaSources[]',
        '[].MediaSources[].Bitrate',
        '[].MediaSources[].Container',
        '[].MediaSources[].DirectStreamUrl',
        '[].MediaSources[].Id',
        '[].MediaSources[].MediaAttachments',
        '[].MediaSources[].MediaAttachments[]',
        '[].MediaSources[].MediaStreams',
        '[].MediaSources[].MediaStreams[]',
        '[].MediaSources[].MediaStreams[].AspectRatio',
        '[].MediaSources[].MediaStreams[].Channels',
        '[].MediaSources[].MediaStreams[].Codec',
        '[].MediaSources[].MediaStreams[].DeliveryUrl',
        '[].MediaSources[].MediaStreams[].DisplayTitle',
        '[].MediaSources[].MediaStreams[].DvProfile',
        '[].MediaSources[].MediaStreams[].Height',
        '[].MediaSources[].MediaStreams[].Index',
        '[].MediaSources[].MediaStreams[].IsDefault',
        '[].MediaSources[].MediaStreams[].IsExternal',
        '[].MediaSources[].MediaStreams[].IsForced',
        '[].MediaSources[].MediaStreams[].IsTextSubtitleStream',
        '[].MediaSources[].MediaStreams[].Language',
        '[].MediaSources[].MediaStreams[].SupportsExternalStream',
        '[].MediaSources[].MediaStreams[].Type',
        '[].MediaSources[].MediaStreams[].VideoRangeType',
        '[].MediaSources[].MediaStreams[].Width',
        '[].MediaSources[].Name',
        '[].MediaSources[].Path',
        '[].MediaSources[].RunTimeTicks',
        '[].MediaSources[].Size',
        '[].MediaSources[].SupportsDirectPlay',
        '[].MediaSources[].SupportsDirectStream',
        '[].MediaSources[].SupportsTranscoding',
        '[].MediaSources[].TranscodingUrl',
        '[].MediaType',
        '[].Name',
        '[].OfficialRating',
        '[].Overview',
        '[].Path',
        '[].People',
        '[].People[]',
        '[].People[].Id',
        '[].People[].Name',
        '[].People[].Role',
        '[].People[].Type',
        '[].PremiereDate',
        '[].ProductionYear',
        '[].ProviderIds',
        '[].RunTimeTicks',
        '[].SortName',
        '[].Studios',
        '[].Studios[]',
        '[].Studios[].Name',
        '[].Type',
        '[].UserData',
        '[].UserData.IsFavorite',
        '[].UserData.LastPlayedDate',
        '[].UserData.PlayCount',
        '[].UserData.PlaybackPositionTicks',
        '[].UserData.Played',
    )),
    'Users-uid-Items-Movie': frozenset((
        'Items',
        'Items[]',
        'Items[].BackdropImageTags',
        'Items[].BackdropImageTags[]',
        'Items[].CommunityRating',
        'Items[].DateCreated',
        'Items[].DateModified',
        'Items[].Genres',
        'Items[].Genres[]',
        'Items[].Id',
        'Items[].ImageTags',
        'Items[].MediaSourceCount',
        'Items[].MediaSources',
        'Items[].MediaSources[]',
        'Items[].MediaSources[].Bitrate',
        'Items[].MediaSources[].Container',
        'Items[].MediaSources[].DirectStreamUrl',
        'Items[].MediaSources[].Id',
        'Items[].MediaSources[].MediaAttachments',
        'Items[].MediaSources[].MediaAttachments[]',
        'Items[].MediaSources[].MediaStreams',
        'Items[].MediaSources[].MediaStreams[]',
        'Items[].MediaSources[].MediaStreams[].AspectRatio',
        'Items[].MediaSources[].MediaStreams[].Channels',
        'Items[].MediaSources[].MediaStreams[].Codec',
        'Items[].MediaSources[].MediaStreams[].DeliveryUrl',
        'Items[].MediaSources[].MediaStreams[].DisplayTitle',
        'Items[].MediaSources[].MediaStreams[].DvProfile',
        'Items[].MediaSources[].MediaStreams[].Height',
        'Items[].MediaSources[].MediaStreams[].Index',
        'Items[].MediaSources[].MediaStreams[].IsDefault',
        'Items[].MediaSources[].MediaStreams[].IsExternal',
        'Items[].MediaSources[].MediaStreams[].IsForced',
        'Items[].MediaSources[].MediaStreams[].IsTextSubtitleStream',
        'Items[].MediaSources[].MediaStreams[].Language',
        'Items[].MediaSources[].MediaStreams[].SupportsExternalStream',
        'Items[].MediaSources[].MediaStreams[].Type',
        'Items[].MediaSources[].MediaStreams[].VideoRangeType',
        'Items[].MediaSources[].MediaStreams[].Width',
        'Items[].MediaSources[].Name',
        'Items[].MediaSources[].Path',
        'Items[].MediaSources[].RunTimeTicks',
        'Items[].MediaSources[].Size',
        'Items[].MediaSources[].SupportsDirectPlay',
        'Items[].MediaSources[].SupportsDirectStream',
        'Items[].MediaSources[].SupportsTranscoding',
        'Items[].MediaSources[].TranscodingUrl',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].OfficialRating',
        'Items[].Overview',
        'Items[].Path',
        'Items[].People',
        'Items[].People[]',
        'Items[].People[].Id',
        'Items[].People[].Name',
        'Items[].People[].Role',
        'Items[].People[].Type',
        'Items[].PremiereDate',
        'Items[].ProductionYear',
        'Items[].ProviderIds',
        'Items[].RunTimeTicks',
        'Items[].SortName',
        'Items[].Studios',
        'Items[].Studios[]',
        'Items[].Studios[].Name',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
        'TotalRecordCount',
    )),
    'Users-uid-Items-Person': frozenset((
        'Items',
        'Items[]',
        'Items[].DateModified',
        'Items[].Id',
        'Items[].ImageTags',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].Overview',
        'Items[].SortName',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
    )),
    'Users-uid-Items-Season': frozenset((
        'Items',
        'Items[]',
        'Items[].DateCreated',
        'Items[].DateModified',
        'Items[].Id',
        'Items[].IndexNumber',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].ParentId',
        'Items[].SeriesId',
        'Items[].SeriesName',
        'Items[].SortName',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
        'TotalRecordCount',
    )),
    'Users-uid-Items-Series': frozenset((
        'Items',
        'Items[]',
        'Items[].BackdropImageTags',
        'Items[].BackdropImageTags[]',
        'Items[].CommunityRating',
        'Items[].DateCreated',
        'Items[].DateModified',
        'Items[].Genres',
        'Items[].Genres[]',
        'Items[].Id',
        'Items[].ImageTags',
        'Items[].MediaType',
        'Items[].Name',
        'Items[].OfficialRating',
        'Items[].Overview',
        'Items[].Path',
        'Items[].People',
        'Items[].People[]',
        'Items[].People[].Id',
        'Items[].People[].Name',
        'Items[].People[].Role',
        'Items[].People[].Type',
        'Items[].PremiereDate',
        'Items[].ProductionYear',
        'Items[].ProviderIds',
        'Items[].SeriesId',
        'Items[].SortName',
        'Items[].Studios',
        'Items[].Studios[]',
        'Items[].Studios[].Name',
        'Items[].Type',
        'Items[].UserData',
        'Items[].UserData.IsFavorite',
        'Items[].UserData.LastPlayedDate',
        'Items[].UserData.PlayCount',
        'Items[].UserData.PlaybackPositionTicks',
        'Items[].UserData.Played',
        'TotalRecordCount',
    )),
    'Users-uid-Items-id': frozenset((
        'BackdropImageTags',
        'BackdropImageTags[]',
        'CommunityRating',
        'DateCreated',
        'DateModified',
        'Genres',
        'Genres[]',
        'Id',
        'ImageTags',
        'IndexNumber',
        'LinkedChildren',
        'LinkedChildren[]',
        'LinkedChildren[].ItemId',
        'LinkedChildren[].Type',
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
        'MediaSources[].DirectStreamUrl',
        'MediaSources[].Id',
        'MediaSources[].MediaAttachments',
        'MediaSources[].MediaAttachments[]',
        'MediaSources[].MediaStreams',
        'MediaSources[].MediaStreams[]',
        'MediaSources[].MediaStreams[].AspectRatio',
        'MediaSources[].MediaStreams[].Channels',
        'MediaSources[].MediaStreams[].Codec',
        'MediaSources[].MediaStreams[].DeliveryUrl',
        'MediaSources[].MediaStreams[].DisplayTitle',
        'MediaSources[].MediaStreams[].DvProfile',
        'MediaSources[].MediaStreams[].Height',
        'MediaSources[].MediaStreams[].Index',
        'MediaSources[].MediaStreams[].IsDefault',
        'MediaSources[].MediaStreams[].IsExternal',
        'MediaSources[].MediaStreams[].IsForced',
        'MediaSources[].MediaStreams[].IsTextSubtitleStream',
        'MediaSources[].MediaStreams[].Language',
        'MediaSources[].MediaStreams[].SupportsExternalStream',
        'MediaSources[].MediaStreams[].Type',
        'MediaSources[].MediaStreams[].VideoRangeType',
        'MediaSources[].MediaStreams[].Width',
        'MediaSources[].Name',
        'MediaSources[].Path',
        'MediaSources[].RunTimeTicks',
        'MediaSources[].Size',
        'MediaSources[].SupportsDirectPlay',
        'MediaSources[].SupportsDirectStream',
        'MediaSources[].SupportsTranscoding',
        'MediaSources[].TranscodingUrl',
        'MediaType',
        'Name',
        'OfficialRating',
        'Overview',
        'ParentId',
        'ParentIndexNumber',
        'Path',
        'People',
        'People[]',
        'People[].Id',
        'People[].Name',
        'People[].Role',
        'People[].Type',
        'PremiereDate',
        'ProductionYear',
        'ProviderIds',
        'RunTimeTicks',
        'SeasonId',
        'SeriesId',
        'SeriesName',
        'SortName',
        'Studios',
        'Studios[]',
        'Studios[].Name',
        'Type',
        'UserData',
        'UserData.IsFavorite',
        'UserData.LastPlayedDate',
        'UserData.PlayCount',
        'UserData.PlaybackPositionTicks',
        'UserData.Played',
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
