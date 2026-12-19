"""Offline shape parity: the fake Jellyfin vs the captured real-server shapes.

``parity-offline`` (every MR) runs this against the committed shapes with no
secrets; ``live-parity`` (tags / schedule / dispatch) re-captures from the real
server and runs it against ``E2E_SHAPES_DIR``.

Comparison contract (Task 16 brief, Step 2): for every shape file, the fake
must produce every entry the real server produced — ``missing = real - fake``
FAILS — while ``fake - real`` only warns, so over-wide fakes stay visible.
Both sides go through :func:`diffable`, the documented comparison view:
``<key>`` placeholders are structural markers (excluded), and int/float
collapse to ``num`` because JSON has a single number type.  The shapes
themselves are ``"<json.path>:<type>"`` strings only — never values.

The last tests are a leak-guard self-test for the capture script's denylist
machinery (fabricated data only), so the guard cannot rot silently offline.
"""

from __future__ import annotations

import asyncio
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
    collect_shapes,
    diffable,
    discover,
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


def test_committed_shapes_have_schema_grammar():
    """Every committed line must be ``<schema path>:<type>`` — values impossible."""
    real = _load_real_shapes()
    assert real, f"no shape files found under {_real_shapes_dir()}"
    assert_no_leaks(real, denylist=set(), secrets=set(), schema_segments=_schema_segments())


# ------------------------------------------------- leak-guard self-tests

def test_dynamic_keys_never_reach_output():
    fabricated_id = "0123456789abcdef0123456789abcdef"  # 32-hex, fabricated
    resp = {
        "Name": "Fabricated",
        "UserItemDataMap": {fabricated_id: {"Played": True}},
        "ProviderIds": {"Imdb": "tt-fabricated"},
    }
    out = shape(resp, allowed={"Name", "UserItemDataMap", "ProviderIds"})
    joined = "\n".join(out)
    assert fabricated_id not in joined
    assert "tt-fabricated" not in joined
    assert "Imdb" not in joined
    assert any(e.startswith("UserItemDataMap.<key>") for e in out)
    assert any(e.startswith("ProviderIds.<key>") for e in out)


def test_type_vocabulary_values_cannot_false_positive():
    # "Movie"/"Series"/"Video" are legitimate VALUES in responses; clipping
    # guarantees they can never surface as path segments, so the denylist
    # must not flag them (the false-positive class this guard is tuned for).
    assert_no_leaks(
        {"demo": {"Items[].Name:str", "Items[].Type:str"}},
        denylist={"Movie", "Series", "Video"},
        secrets=set(),
        schema_segments={"Items", "Name", "Type"},
    )


def test_schema_vocabulary_values_are_exempt():
    # Documented exemption: a value equal to a schema word is indistinguishable
    # from the schema itself and cannot leak past the key filter.
    assert_no_leaks(
        {"demo": {"Items[].Name:str"}},
        denylist={"Name"},
        secrets=set(),
        schema_segments={"Items", "Name"},
    )


def test_leak_assertion_fires_on_real_data():
    # Long value (>= 12 chars): substring tier.
    with pytest.raises(SystemExit):
        assert_no_leaks(
            {"demo": {"Items[].MyFabricatedTitle:str"}},
            denylist={"MyFabricatedTitle"},
            secrets=set(),
            schema_segments={"Items", "Name"},
        )
    # Short value (3..11 chars): whole-segment tier.
    with pytest.raises(SystemExit):
        assert_no_leaks(
            {"demo": {"Items[].Home:str"}},
            denylist={"Home"},
            secrets=set(),
            schema_segments={"Items", "Name"},
        )
    # Secret (>= 4 chars): substring tier, no vocabulary exemption.
    with pytest.raises(SystemExit):
        assert_no_leaks(
            {"demo": {"Items[].zzabcd1234zz:str"}},
            denylist=set(),
            secrets={"abcd1234"},
            schema_segments={"Items", "Name"},
        )
