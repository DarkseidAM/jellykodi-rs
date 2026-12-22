"""Offline shape parity: the fake Jellyfin vs the captured real-server shapes.

``parity-offline`` (every MR) runs this against the committed shapes with no
secrets; ``live-parity`` (tags / schedule / dispatch) re-captures from the real
server and runs it against ``E2E_SHAPES_DIR``.

Comparison contract (Task 16 brief, Step 2): for every shape file, the fake
must produce every entry the real server produced — ``missing = real - fake``
FAILS — while ``fake - real`` only warns, so over-wide fakes stay visible.
Both sides go through :func:`diffable`, the documented comparison view:
terminal ``<key>`` placeholders are structural markers (excluded), static
fields beneath a collapsed key stay comparable, and int/float collapse to
``num`` because JSON has a single number type.  The shapes themselves are
``"<json.path>:<type>"`` strings only — never values.

The last tests are a leak-guard self-test for the capture script's denylist
machinery (fabricated data only), so the guard cannot rot silently offline.
"""

from __future__ import annotations

import asyncio
import datetime
import json
import os
import pathlib
import sys
import warnings

import pytest

_REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))

from e2e.parity.capture_shapes import (  # noqa: E402
    SCHEMA,
    _prime_fake,
    assert_no_leaks,
    collect_dynamic_keys,
    collect_shapes,
    collect_strings,
    diffable,
    discover,
    kodi_delta_windows,
    named,
    shape,
)

#: The fake models one fabricated user; ids live in request URLs only.
FAKE_USER_ID = "test-user"


def _real_shapes_dir() -> pathlib.Path:
    env = os.environ.get("E2E_SHAPES_DIR")
    return pathlib.Path(env) if env else _REPO_ROOT / "e2e" / "fixtures" / "shapes"


def _load_real_shapes() -> dict:
    shapes_dir = _real_shapes_dir()
    return {
        path.stem: set(json.loads(path.read_text(encoding="utf-8")))
        for path in sorted(shapes_dir.glob("*.json"))
    }


def _schema_segments() -> set:
    return {
        seg.removesuffix("[]") or "[]"
        for paths in SCHEMA.values()
        for path in paths
        for seg in path.split(".")
    }


@pytest.fixture(scope="module")
def fake_shapes():
    """Collect the fake's shapes for the same endpoint inventory."""
    from e2e.fakejellyfin.app import start_fake
    from e2e.fixtures.library import build_library

    fake = asyncio.run(start_fake(build_library()))
    try:
        ctx = discover(fake.base_url, token="", user_id=FAKE_USER_ID)
        yield collect_shapes(
            fake.base_url,
            "",
            ctx,
            for_fake=True,
            prime_hook=lambda: _prime_fake(fake),
        )
    finally:
        asyncio.run(fake.close())


def test_fake_matches_real_shapes(fake_shapes):
    real = _load_real_shapes()
    assert real, f"no shape files found under {_real_shapes_dir()}"
    failures = []
    for name in sorted(real):
        expected = diffable(real[name])
        got = diffable(fake_shapes.get(name, set()))
        missing = sorted(expected - got)
        if missing:
            failures.append(f"{name}: fake is missing real fields: {missing}")
        extra = sorted(got - expected)
        if extra:
            shown = extra[:40]
            suffix = f" ... (+{len(extra) - 40} more)" if len(extra) > 40 else ""
            warnings.warn(f"{name}: fake is wider than real: {shown}{suffix}")
    for name in sorted(set(fake_shapes) - set(real)):
        warnings.warn(f"{name}: fake produces a shape the real capture did not")
    assert not failures, "fake is missing real fields:\n" + "\n".join(failures)


def test_kodi_delta_windows_probe_recent_first():
    # A fixed 2020 watermark made the plugin scan six years of history and
    # eventually exceed the request timeout (live-parity, 2026-12-22).
    windows = kodi_delta_windows()
    assert len(windows) > 1
    assert len(set(windows)) == len(windows)
    now = datetime.datetime.now(datetime.timezone.utc).replace(tzinfo=None)
    first = datetime.datetime.strptime(windows[0][:19], "%Y-%m-%dT%H:%M:%S")
    assert abs((now - first) - datetime.timedelta(days=30)) <= datetime.timedelta(days=1)
    assert windows[0] > windows[1], "narrowest window is probed first"


def _delta_probe():
    from e2e.parity.capture_shapes import Probe

    return Probe("probe", "GET", "/delta", [("LastUpdateDT", "fabricated")])


def _all_delta_groups():
    from e2e.parity.capture_shapes import KODI_DELTA_GROUPS

    return {group: ["fabricated"] for group in KODI_DELTA_GROUPS}


def test_kodi_delta_stops_once_every_group_has_entries(monkeypatch):
    from e2e.parity import capture_shapes

    calls = []

    def fake_request(base, token, probe):
        calls.append(dict(probe.query)["LastUpdateDT"])
        return _all_delta_groups()

    monkeypatch.setattr(capture_shapes, "request", fake_request)
    response = capture_shapes.kodi_delta("http://unused", "", _delta_probe())

    assert response == _all_delta_groups()
    assert calls == [capture_shapes.kodi_delta_windows()[0]], "only the narrowest window is probed"


def test_kodi_delta_merges_groups_across_windows(monkeypatch):
    from e2e.parity import capture_shapes

    calls = []

    def fake_request(base, token, probe):
        calls.append(dict(probe.query)["LastUpdateDT"])
        if len(calls) == 1:
            # A recent window can carry additions without any user-data change.
            return {"ItemsAdded": ["added"]}
        return {
            "ItemsUpdated": ["updated"],
            "UserDataChanged": ["changed"],
            "ItemsRemoved": ["removed"],
        }

    monkeypatch.setattr(capture_shapes, "request", fake_request)
    response = capture_shapes.kodi_delta("http://unused", "", _delta_probe())

    assert calls == capture_shapes.kodi_delta_windows()
    assert response["ItemsAdded"] == ["added"]
    assert response["UserDataChanged"] == ["changed"]


def test_kodi_delta_keeps_empty_group_arrays(monkeypatch):
    from e2e.parity import capture_shapes

    calls = []

    def fake_request(base, token, probe):
        calls.append(dict(probe.query)["LastUpdateDT"])
        if len(calls) == 1:
            return {"ItemsAdded": ["added"]}
        return {"ItemsAdded": [], "ItemsUpdated": [], "UserDataChanged": []}

    monkeypatch.setattr(capture_shapes, "request", fake_request)
    response = capture_shapes.kodi_delta("http://unused", "", _delta_probe())

    assert response["ItemsAdded"] == ["added"]
    assert response["ItemsUpdated"] == [], "empty group arrays still carry their shape marker"
    assert response["UserDataChanged"] == []


def test_kodi_delta_fails_when_a_window_fails_and_coverage_is_incomplete(monkeypatch):
    from e2e.parity import capture_shapes

    calls = []

    def fake_request(base, token, probe):
        calls.append(dict(probe.query)["LastUpdateDT"])
        if len(calls) == 1:
            return {"ItemsAdded": ["added"]}
        raise capture_shapes.CaptureError("probe: TimeoutError")

    monkeypatch.setattr(capture_shapes, "request", fake_request)
    with pytest.raises(capture_shapes.CaptureError, match="TimeoutError"):
        capture_shapes.kodi_delta("http://unused", "", _delta_probe())


def test_kodi_delta_skips_a_failed_window(monkeypatch):
    from e2e.parity import capture_shapes

    calls = []

    def fake_request(base, token, probe):
        calls.append(dict(probe.query)["LastUpdateDT"])
        if len(calls) == 1:
            raise capture_shapes.CaptureError("probe: TimeoutError")
        return _all_delta_groups()

    monkeypatch.setattr(capture_shapes, "request", fake_request)
    response = capture_shapes.kodi_delta("http://unused", "", _delta_probe())

    assert response == _all_delta_groups()
    assert calls == capture_shapes.kodi_delta_windows()


def test_kodi_delta_fails_when_no_window_has_entries(monkeypatch):
    from e2e.parity import capture_shapes

    monkeypatch.setattr(capture_shapes, "request", lambda *args: {"ItemsAdded": []})
    with pytest.raises(capture_shapes.CaptureError, match="empty delta for every window"):
        capture_shapes.kodi_delta("http://unused", "", _delta_probe())


def test_fake_next_up_carries_the_real_userdata_last_played_type(fake_shapes):
    # Issue #24: a real /Shows/NextUp serializes
    # Items[].UserData.LastPlayedDate:str for items with play history. A null
    # stamp surfaces as :NoneType, which diffable() does not collapse into :str.
    assert (
        "Items[].UserData.LastPlayedDate:str"
        in diffable(fake_shapes["Shows-NextUp"])
    )


def test_committed_shapes_have_schema_grammar():
    """Every committed line must be ``<schema path>:<type>`` — values impossible."""
    real = _load_real_shapes()
    assert real, f"no shape files found under {_real_shapes_dir()}"
    assert_no_leaks(real, values=set(), dyn_keys=set(), secrets=set(),
                    schema_segments=_schema_segments())


# ------------------------------------------------- leak-guard self-tests

def test_redirect_origins_normalize_default_ports():
    from e2e.parity.capture_shapes import _origin

    assert _origin("https://example.test/x") == _origin("https://example.test:443/y")
    assert _origin("http://example.test/x") == _origin("http://example.test:80/y")
    assert _origin("http://example.test") != _origin("https://example.test")
    assert _origin("https://example.test:8443") != _origin("https://example.test")


def test_dynamic_map_static_children_stay_comparable():
    # Static fields beneath a collapsed <key> are schema, not data: a real
    # shape entry the fake lacks must remain in `missing`. Terminal <key>
    # entries stay excluded as structural markers.
    real = {
        "UserItemDataMap.<key>.Played:bool",
        "UserItemDataMap.<key>.LastPlayedDate:str",
        "ProviderIds.<key>:str",
        "ImageBlurHashes.<key>.<key>:str",
    }
    fake = {
        "ProviderIds.<key>:str",
        "ImageBlurHashes.<key>.<key>:str",
    }
    comparable = named(real)
    assert "UserItemDataMap.<key>.Played:bool" in comparable
    assert "UserItemDataMap.<key>.LastPlayedDate:str" in comparable
    assert "ProviderIds.<key>:str" not in comparable
    assert "ImageBlurHashes.<key>.<key>:str" not in comparable
    missing = diffable(real) - diffable(fake)
    assert "UserItemDataMap.<key>.Played:bool" in missing
    assert "UserItemDataMap.<key>.LastPlayedDate:str" in missing


def test_dynamic_keys_never_reach_output():
    fabricated_id = "0123456789abcdef0123456789abcdef"  # 32-hex, fabricated
    resp = {
        "Name": "Fabricated",
        "UserItemDataMap": {fabricated_id: {"Played": True}},
        "ProviderIds": {"Imdb": "tt-fabricated"},
    }
    out = shape(resp, id_values={fabricated_id})
    joined = "\n".join(out)
    assert fabricated_id not in joined
    assert "tt-fabricated" not in joined
    assert "Imdb" not in joined
    assert any(e.startswith("UserItemDataMap.<key>") for e in out)
    assert any(e.startswith("ProviderIds.<key>") for e in out)
    # Static field names inside the value-keyed map survive; only the
    # dynamic key collapses.
    assert "UserItemDataMap.<key>.Played:bool" in out


def test_value_keyed_maps_are_collapsed():
    # A map keyed by data outside DYNAMIC_MAPS: the key is no possible schema
    # name (data by elimination), so it MUST collapse — the values-as-keys
    # vector (uid / title / id strings used as map keys).
    fabricated_id = "jf-item-0123"
    resp = {"Id": fabricated_id, "ById": {fabricated_id: {"Played": True}}}
    out = shape(resp)
    joined = "\n".join(out)
    assert fabricated_id not in joined
    assert "ById.<key>.Played:bool" in out
    assert "Id:str" in out


def test_id_shaped_keys_in_unknown_maps_must_collapse():
    # ID-shaped keys are demonstrably dynamic BY SHAPE regardless of
    # container: GUID-ish strings, IMDb tt-ids and bare numeric ids.
    guid = "0f8fad5b-d9cb-469f-a165-70867728950e"
    resp = {"ById": {guid: {"Played": True},
                     "tt0133093": {"Played": True},
                     "42": {"Played": True}}}
    out = shape(resp)
    joined = "\n".join(out)
    assert "ById.<key>.Played:bool" in out
    assert guid not in joined
    assert "tt0133093" not in joined
    assert "42" not in joined


def test_user_item_data_map_uid_key_must_collapse():
    # Keys inside a DYNAMIC_MAPS container collapse BY RULE — even a
    # name-shaped uid key (the map is keyed by data whatever the key looks
    # like).
    resp = {"UserItemDataMap": {"testuser": {"Played": True}}}
    out = shape(resp)
    assert "UserItemDataMap.<key>.Played:bool" in out
    assert not any("testuser" in e for e in out)


def test_token_or_uid_key_must_collapse():
    # A key that exactly equals the captured token/uid collapses even when
    # name-shaped: a secret is never echoed, not even as a key name.
    token = "abcdef1234567890"
    resp = {"ByToken": {token: {"Seen": True}}}
    out = shape(resp, id_values={token})
    assert "ByToken.<key>.Seen:bool" in out
    assert not any(token in e for e in out)


def test_lockedfields_value_equal_to_field_name_is_not_collapsed():
    # REGRESSION class (fix round 2): Jellyfin `LockedFields` arrays and
    # `DisplayOrder` values put FIELD-NAME strings into the value corpus.  A
    # plain key/value coincidence must never collapse the same-named field
    # key: `CommunityRating`/`PremiereDate` stay NAMED end-to-end (shape ->
    # leak guard -> named()).
    resp = {
        "Items": [{
            "CommunityRating": 7.5,
            "PremiereDate": "2021-03-04T00:00:00.000Z",
            "DisplayOrder": "PremiereDate",
            "LockedFields": ["CommunityRating", "PremiereDate"],
        }],
    }
    values = collect_strings(resp, set())
    assert {"CommunityRating", "PremiereDate"} <= values  # the collision is real
    dyn_keys = collect_dynamic_keys(resp, set(), set())
    assert "CommunityRating" not in dyn_keys
    assert "PremiereDate" not in dyn_keys
    files = {"demo": shape(resp)}
    assert not any("<key>" in e for e in files["demo"])
    # End-to-end through the leak guard with the production vocabulary (as
    # run_capture derives from SCHEMA): no tier fires, the value tiers'
    # schema-vocabulary exemption covers the indistinguishable coincidence.
    assert_no_leaks(files, values=values, dyn_keys=dyn_keys, secrets=set(),
                    schema_segments=_schema_segments())
    named_entries = named(files["demo"])
    assert "Items[].CommunityRating:float" in named_entries
    assert "Items[].PremiereDate:str" in named_entries
    assert "Items[].DisplayOrder:str" in named_entries


def test_static_short_field_names_are_not_collapsed():
    # A static field name that equals a short word must NOT be collapsed —
    # names are schema, not values, no matter how data-like they look.
    resp = {
        "Id": "jf-1",
        "Name": "JF Fabricated",
        "Type": "Movie",
        "Status": "Continuing",
        "Items": [],
    }
    out = shape(resp)
    assert "Id:str" in out
    assert "Name:str" in out
    assert "Type:str" in out
    assert "Status:str" in out
    assert "Items[]:array" in out
    assert not any("<key>" in e for e in out)


def test_type_vocabulary_values_cannot_false_positive():
    # "Movie"/"Series"/"Video" are legitimate VALUES in responses; keeping
    # field names can never surface them as path segments, so the denylist
    # must not flag them (the false-positive class this guard is tuned for).
    assert_no_leaks(
        {"demo": {"Items[].Name:str", "Items[].Type:str"}},
        values={"Movie", "Series", "Video"},
        dyn_keys=set(),
        secrets=set(),
        schema_segments={"Items", "Name", "Type"},
    )


def test_schema_vocabulary_values_are_exempt():
    # Documented exemption: a value equal to a schema word is indistinguishable
    # from the schema itself and cannot leak past the dynamic-key rule.
    assert_no_leaks(
        {"demo": {"Items[].Name:str"}},
        values={"Name"},
        dyn_keys=set(),
        secrets=set(),
        schema_segments={"Items", "Name"},
    )


def test_static_field_names_cannot_trip_used_as_key():
    # Static field names are never denylist members (collect_strings collects
    # values only), so a whole segment matching a field name cannot trip the
    # "used as key" tier even when the name is short and data-like.
    assert_no_leaks(
        {"demo": {"Items[].Home:str", "Items[].Name:str"}},
        values=set(),
        dyn_keys=set(),
        secrets=set(),
        schema_segments={"Items", "Name", "Home"},
    )
    # ...but a dynamic value-key that survives into a segment must trip it.
    with pytest.raises(SystemExit):
        assert_no_leaks(
            {"demo": {"Items[].Home:str"}},
            values=set(),
            dyn_keys={"Home"},
            secrets=set(),
            schema_segments={"Items", "Name"},
        )


def test_leak_assertion_fires_on_real_data():
    # Long value (>= 12 chars): substring tier.
    with pytest.raises(SystemExit):
        assert_no_leaks(
            {"demo": {"Items[].MyFabricatedTitle:str"}},
            values={"MyFabricatedTitle"},
            dyn_keys=set(),
            secrets=set(),
            schema_segments={"Items", "Name"},
        )
    # Short value (3..11 chars): whole-segment tier.
    with pytest.raises(SystemExit):
        assert_no_leaks(
            {"demo": {"Items[].Home:str"}},
            values={"Home"},
            dyn_keys=set(),
            secrets=set(),
            schema_segments={"Items", "Name"},
        )
    # Secret (>= 4 chars): substring tier, no vocabulary exemption.
    with pytest.raises(SystemExit):
        assert_no_leaks(
            {"demo": {"Items[].zzabcd1234zz:str"}},
            values=set(),
            dyn_keys=set(),
            secrets={"abcd1234"},
            schema_segments={"Items", "Name"},
        )
