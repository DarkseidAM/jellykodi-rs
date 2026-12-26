#!/usr/bin/env python3
"""Extract release notes from CHANGELOG.md and inject Kodi <news> into addon.xml."""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path
from xml.sax.saxutils import escape as xml_escape

VERSION_HEADER_RE = re.compile(r"^(#{2,3})\s+(?:\[?v?(\d+\.\d+\.\d+(?:[-+][^\s\]]+)?)\]?)")
MD_LINK_RE = re.compile(r"\[([^\]]+)\]\([^)]+\)")
COMMIT_HASH_TRAIL_RE = re.compile(r"\s*\(\[[0-9a-f]{7,40}\]\([^)]+\)\)\s*$")
BOLD_RE = re.compile(r"\*\*([^*]+)\*\*")


def extract_section(changelog_text: str, version: str) -> str:
    """Return the full markdown section for `version` (including its heading)."""
    target = version.lstrip("v")
    lines = changelog_text.splitlines()
    start_idx: int | None = None
    end_idx = len(lines)

    for idx, line in enumerate(lines):
        m = VERSION_HEADER_RE.match(line)
        if not m:
            continue
        found_ver = m.group(2)
        if start_idx is None:
            if found_ver == target:
                start_idx = idx
        else:
            end_idx = idx
            break

    if start_idx is None:
        raise ValueError(f"version {target!r} not found in changelog")

    return "\n".join(lines[start_idx:end_idx]).strip()


def markdown_to_kodi_news(section_md: str) -> str:
    """Convert a CHANGELOG.md version section into clean plain text for Kodi <news>."""
    lines = section_md.splitlines()
    if lines and VERSION_HEADER_RE.match(lines[0]):
        lines = lines[1:]

    out: list[str] = []
    for raw in lines:
        line = raw.rstrip()
        if not line.strip():
            if out and out[-1] != "":
                out.append("")
            continue
        if line.startswith("### "):
            heading = line[4:].strip()
            out.append(f"[B]{heading}[/B]")
            continue
        cleaned = COMMIT_HASH_TRAIL_RE.sub("", line)
        cleaned = MD_LINK_RE.sub(r"\1", cleaned)
        cleaned = BOLD_RE.sub(r"\1", cleaned)
        cleaned = cleaned.replace("`", "")
        if cleaned.startswith("* "):
            cleaned = "- " + cleaned[2:]
        out.append(cleaned)

    return "\n".join(out).strip()


def inject_addon_news(addon_xml_text: str, news_text: str) -> str:
    """Insert or replace <news> inside <extension point="xbmc.addon.metadata">."""
    escaped = xml_escape(news_text)
    news_tag = f"<news>{escaped}</news>"

    meta_re = re.compile(
        r'(<extension\b[^>]*\bpoint="xbmc\.addon\.metadata"[^>]*>)(.*?)(</extension>)',
        re.DOTALL,
    )
    m = meta_re.search(addon_xml_text)
    if not m:
        raise ValueError("missing xbmc.addon.metadata <extension> in addon.xml")

    open_tag, inner, close_tag = m.group(1), m.group(2), m.group(3)
    existing_news_re = re.compile(r"<news>.*?</news>", re.DOTALL)
    if existing_news_re.search(inner):
        new_inner = existing_news_re.sub(lambda _: news_tag, inner, count=1)
    else:
        indent = "    "
        close_indent = "  "
        if not inner.endswith("\n"):
            inner += "\n"
        new_inner = f"{inner}{indent}{news_tag}\n{close_indent}"

    return (
        addon_xml_text[: m.start()]
        + open_tag
        + new_inner
        + close_tag
        + addon_xml_text[m.end() :]
    )


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    sub = ap.add_subparsers(dest="cmd", required=True)

    p_ext = sub.add_parser("extract", help="Extract version section from CHANGELOG.md")
    p_ext.add_argument("--changelog", type=Path, required=True)
    p_ext.add_argument("--version", required=True)
    p_ext.add_argument("--format", choices=["markdown", "kodi"], default="markdown")
    p_ext.add_argument("--out", type=Path)
    p_ext.add_argument("--allow-missing", action="store_true")

    p_inj = sub.add_parser("inject", help="Inject <news> into addon.xml")
    p_inj.add_argument("--addon-xml", type=Path, required=True)
    p_inj.add_argument("--changelog", type=Path, required=True)
    p_inj.add_argument("--version", required=True)
    p_inj.add_argument("--allow-missing", action="store_true")

    args = ap.parse_args(argv)
    changelog_text = args.changelog.read_text(encoding="utf-8")

    try:
        section = extract_section(changelog_text, args.version)
    except ValueError as exc:
        if args.allow_missing:
            print(f"warning: {exc}", file=sys.stderr)
            return 0
        print(f"error: {exc}", file=sys.stderr)
        return 1

    if args.cmd == "extract":
        rendered = section if args.format == "markdown" else markdown_to_kodi_news(section)
        if args.out:
            args.out.write_text(rendered + "\n", encoding="utf-8")
        else:
            print(rendered)
        return 0

    news = markdown_to_kodi_news(section)
    if not news:
        if args.allow_missing:
            return 0
        print(f"error: empty news section for {args.version}", file=sys.stderr)
        return 1

    xml_text = args.addon_xml.read_text(encoding="utf-8")
    updated = inject_addon_news(xml_text, news)
    args.addon_xml.write_text(updated, encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
