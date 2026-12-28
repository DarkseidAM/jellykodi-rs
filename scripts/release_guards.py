#!/usr/bin/env python3
"""Release workflow guards for GitHub Pages version checks and draft rerun recovery."""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.request
import uuid
import xml.etree.ElementTree as ET
from typing import Callable

ADDON_ID = "plugin.video.jellykodi"
RELEASE_TAG_RE = re.compile(r"^v\d+\.\d+\.\d+$")
SEMVER_RE = re.compile(r"^v?(\d+)\.(\d+)\.(\d+)")


def semver(v: str) -> tuple[int, int, int]:
    """Parse a release version or tag (e.g. 'v0.8.1' or '0.8.1') into a 3-tuple."""
    m = SEMVER_RE.match(v.strip())
    return (int(m.group(1)), int(m.group(2)), int(m.group(3))) if m else (0, 0, 0)


def build_pages_addons_url(owner: str, repository: str) -> str:
    """Build the GitHub Pages addons.xml URL with a lowercase DNS owner label."""
    repo_name = repository.split("/", 1)[1] if "/" in repository else repository
    return f"https://{owner.lower()}.github.io/{repo_name}/addons.xml"


def parse_addon_version(
    xml_data: bytes | str, addon_id: str = ADDON_ID
) -> str | None:
    """Extract the version attribute for addon_id from an addons.xml payload."""
    root = ET.fromstring(xml_data)
    for el in root.findall("addon"):
        if el.attrib.get("id") == addon_id:
            return el.attrib.get("version")
    return None


def should_deploy_pages(
    cand_version: str,
    live_feed_version: str | None,
    published_tags: list[str],
    is_dispatch: bool,
) -> tuple[bool, str]:
    """Decide whether a candidate version should overwrite the live Pages feed.

    Prefers the live Pages feed version so a higher GitHub Release whose Pages
    deploy failed does not block a lower release that is still newer than what
    Kodi clients currently see. Falls back to published GitHub release tags when
    the live feed cannot be fetched (e.g. first deploy / 404).
    """
    if is_dispatch:
        return True, "manual dispatch"

    cand = semver(cand_version)
    if live_feed_version is not None:
        live = semver(live_feed_version)
        if cand >= live:
            return True, f"candidate {cand_version} >= live feed {live_feed_version}"
        return False, f"candidate {cand_version} < live feed {live_feed_version}"

    valid_tags = [
        (semver(tag.strip()), tag.strip())
        for tag in published_tags
        if RELEASE_TAG_RE.match(tag.strip())
    ]
    if not valid_tags:
        return True, "no live feed or published releases found"

    max_ver, max_tag = max(valid_tags, key=lambda item: item[0])
    if cand >= max_ver:
        return True, f"candidate {cand_version} >= highest published release {max_tag}"
    return (
        False,
        f"candidate {cand_version} < highest published release {max_tag} (live feed unavailable)",
    )


def find_draft_release_for_sha(
    releases: list[dict],
    target_sha: str,
    resolve_tag_sha: Callable[[str], str | None],
) -> dict | None:
    """Return metadata for a draft release tag pointing to target_sha, if any."""
    if not target_sha:
        return None

    for rel in releases:
        if not rel.get("draft"):
            continue
        tag_name = (rel.get("tag_name") or "").strip()
        if not RELEASE_TAG_RE.match(tag_name):
            continue
        resolved = resolve_tag_sha(tag_name)
        if resolved == target_sha:
            return {
                "tag_name": tag_name,
                "version": tag_name[1:],
                "body": rel.get("body") or "",
                "sha": target_sha,
            }
    return None


def fetch_live_feed_version(pages_url: str, timeout: int = 15) -> str | None:
    """Fetch addons.xml from GitHub Pages and return the plugin version, or None."""
    req = urllib.request.Request(
        pages_url,
        headers={"User-Agent": "jellykodi-rs-release-guards"},
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            data = resp.read()
        return parse_addon_version(data)
    except (urllib.error.URLError, urllib.error.HTTPError, OSError, ET.ParseError) as exc:
        print(f"Live feed check unavailable for {pages_url}: {exc}", file=sys.stderr)
        return None


def gh_api_json(endpoint: str) -> dict | list:
    """Call `gh api <endpoint>` and parse its JSON response."""
    raw = subprocess.check_output(["gh", "api", endpoint], text=True)
    return json.loads(raw)


def fetch_releases(repository: str) -> list[dict]:
    """Fetch all releases for repository using paginated GitHub API calls."""
    raw = subprocess.check_output(
        [
            "gh",
            "api",
            "--paginate",
            "--slurp",
            f"repos/{repository}/releases?per_page=100",
        ],
        text=True,
    )
    pages = json.loads(raw)
    releases: list[dict] = []
    for page in pages:
        if isinstance(page, list):
            releases.extend(page)
    return releases


def resolve_tag_commit_sha(repository: str, tag_name: str) -> str | None:
    """Resolve a lightweight or annotated git tag to its target commit SHA."""
    try:
        ref = gh_api_json(f"repos/{repository}/git/ref/tags/{tag_name}")
    except (subprocess.CalledProcessError, json.JSONDecodeError, OSError):
        return None

    if not isinstance(ref, dict):
        return None
    obj = ref.get("object")
    for _ in range(5):
        if not isinstance(obj, dict):
            return None
        obj_type = obj.get("type")
        obj_sha = obj.get("sha")
        if obj_type == "commit" and isinstance(obj_sha, str):
            return obj_sha
        if obj_type == "tag" and isinstance(obj_sha, str):
            try:
                tag_obj = gh_api_json(f"repos/{repository}/git/tags/{obj_sha}")
            except (subprocess.CalledProcessError, json.JSONDecodeError, OSError):
                return None
            if not isinstance(tag_obj, dict):
                return None
            obj = tag_obj.get("object")
            continue
        return None
    return None


def write_github_output(output_path: str | None, values: dict[str, str]) -> None:
    """Append key/value pairs to GITHUB_OUTPUT using a random heredoc for multiline values."""
    if not output_path:
        return
    with open(output_path, "a", encoding="utf-8") as fh:
        for key, value in values.items():
            if "\n" in value or "\r" in value:
                delim = f"__EOF_{uuid.uuid4().hex}__"
                while delim in value:
                    delim = f"__EOF_{uuid.uuid4().hex}__"
                fh.write(f"{key}<<{delim}\n{value}\n{delim}\n")
            else:
                fh.write(f"{key}={value}\n")


def cmd_pages_guard(args: argparse.Namespace) -> int:
    with open(args.addons_xml, "rb") as fh:
        cand = parse_addon_version(fh.read())
    if not cand:
        print(f"Could not find {ADDON_ID} version in {args.addons_xml}", file=sys.stderr)
        return 1

    is_dispatch = args.is_dispatch or os.environ.get("IS_DISPATCH", "").lower() == "true"

    live_feed_version: str | None = None
    published_tags: list[str] = []

    if not is_dispatch:
        pages_url = args.pages_url
        if not pages_url:
            owner = os.environ.get("GITHUB_REPOSITORY_OWNER", "")
            repo = args.repository
            if owner and repo:
                pages_url = build_pages_addons_url(owner, repo)
        if pages_url:
            live_feed_version = fetch_live_feed_version(pages_url)

        if live_feed_version is None and args.repository:
            releases = fetch_releases(args.repository)
            published_tags = [
                rel["tag_name"]
                for rel in releases
                if not rel.get("draft")
                and not rel.get("prerelease")
                and isinstance(rel.get("tag_name"), str)
            ]

    allow, reason = should_deploy_pages(cand, live_feed_version, published_tags, is_dispatch)
    if allow:
        print(f"Allowing Pages deploy for {cand}: {reason}")
    else:
        print(f"::notice::Skipping Pages deploy for {cand}; {reason}.")

    write_github_output(args.output, {"allow": "true" if allow else "false"})
    return 0


def cmd_recover_draft(args: argparse.Namespace) -> int:
    if not args.repository or not args.sha:
        write_github_output(args.output, {"release_created": "false"})
        return 0

    releases = fetch_releases(args.repository)
    found = find_draft_release_for_sha(
        releases,
        args.sha,
        lambda tag: resolve_tag_commit_sha(args.repository, tag),
    )
    if not found:
        print(f"No draft release found matching {args.sha}")
        write_github_output(args.output, {"release_created": "false"})
        return 0

    print(f"Recovered draft release {found['tag_name']} for {args.sha}")
    write_github_output(
        args.output,
        {
            "release_created": "true",
            "tag_name": found["tag_name"],
            "version": found["version"],
            "body": found["body"],
            "sha": found["sha"],
        },
    )
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="GitHub Actions release guards")
    subparsers = parser.add_subparsers(dest="command", required=True)

    p_pages = subparsers.add_parser("pages-guard", help="Guard Pages deploy against downgrades")
    p_pages.add_argument("--addons-xml", required=True, help="Path to candidate repo-dist/addons.xml")
    p_pages.add_argument("--pages-url", default="", help="Live GitHub Pages addons.xml URL")
    p_pages.add_argument(
        "--repository",
        default=os.environ.get("GITHUB_REPOSITORY", ""),
        help="GitHub owner/repo for fallback release lookup",
    )
    p_pages.add_argument("--is-dispatch", action="store_true", help="True for workflow_dispatch")
    p_pages.add_argument(
        "--output",
        default=os.environ.get("GITHUB_OUTPUT", ""),
        help="Path to GITHUB_OUTPUT file",
    )
    p_pages.set_defaults(func=cmd_pages_guard)

    p_recover = subparsers.add_parser(
        "recover-draft", help="Recover a draft release matching GITHUB_SHA on rerun"
    )
    p_recover.add_argument(
        "--repository",
        default=os.environ.get("GITHUB_REPOSITORY", ""),
        help="GitHub owner/repo",
    )
    p_recover.add_argument(
        "--sha",
        default=os.environ.get("GITHUB_SHA", ""),
        help="Target commit SHA to match against draft release tags",
    )
    p_recover.add_argument(
        "--output",
        default=os.environ.get("GITHUB_OUTPUT", ""),
        help="Path to GITHUB_OUTPUT file",
    )
    p_recover.set_defaults(func=cmd_recover_draft)

    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
