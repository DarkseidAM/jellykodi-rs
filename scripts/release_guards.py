#!/usr/bin/env python3
"""Release workflow guards for GitHub Pages version checks and draft rerun recovery."""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request
import uuid
import xml.etree.ElementTree as ET
from typing import Callable

ADDON_ID = "plugin.video.jellykodi"
RELEASE_TAG_RE = re.compile(r"^v\d+\.\d+\.\d+$")
SEMVER_RE = re.compile(r"^v?(\d+)\.(\d+)\.(\d+)")


class TagLookupError(RuntimeError):
    """A tag lookup failed after retries or returned an unusable payload."""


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
    last_pages_tag: str | None = None,
) -> tuple[bool, str]:
    """Decide whether a candidate version should overwrite the live Pages feed.

    Prefers the higher of the live Pages feed version and the latest successful
    github-pages deployment tag so a stale CDN response cannot permit a
    downgrade after a queued deployment completes, while a higher GitHub Release
    whose Pages deploy failed does not block a lower release. Falls back to
    published GitHub release tags only when neither signal is available.
    """
    if is_dispatch:
        return True, "manual dispatch"

    cand = semver(cand_version)
    known: list[tuple[tuple[int, int, int], str]] = []
    if live_feed_version is not None:
        known.append((semver(live_feed_version), f"live feed {live_feed_version}"))
    if last_pages_tag and RELEASE_TAG_RE.match(last_pages_tag.strip()):
        tag = last_pages_tag.strip()
        known.append((semver(tag), f"last successful Pages deploy {tag}"))

    if known:
        best_ver, best_label = max(known, key=lambda item: item[0])
        if cand >= best_ver:
            return True, f"candidate {cand_version} >= {best_label}"
        return False, f"candidate {cand_version} < {best_label}"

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
    """Return metadata for the unique draft release tag pointing to target_sha.

    Raises ValueError when multiple draft releases point to the same commit.
    """
    if not target_sha:
        return None

    matches: list[dict] = []
    for rel in releases:
        if not rel.get("draft"):
            continue
        tag_name = (rel.get("tag_name") or "").strip()
        if not RELEASE_TAG_RE.match(tag_name):
            continue
        resolved = resolve_tag_sha(tag_name)
        if resolved == target_sha:
            matches.append(
                {
                    "tag_name": tag_name,
                    "version": tag_name[1:],
                    "body": rel.get("body") or "",
                    "sha": target_sha,
                }
            )
    if len(matches) > 1:
        tags = ", ".join(m["tag_name"] for m in matches)
        raise ValueError(f"Ambiguous draft releases matching {target_sha}: {tags}")
    return matches[0] if matches else None


def fetch_live_feed_version(pages_url: str, timeout: int = 15) -> str | None:
    """Fetch addons.xml from GitHub Pages (cache-busted) and return the plugin version."""
    sep = "&" if "?" in pages_url else "?"
    busted_url = f"{pages_url}{sep}_={uuid.uuid4().hex}"
    req = urllib.request.Request(
        busted_url,
        headers={
            "User-Agent": "jellykodi-rs-release-guards",
            "Cache-Control": "no-cache",
            "Pragma": "no-cache",
        },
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


def fetch_paginated_json(endpoint: str) -> list[dict]:
    """Fetch all pages of a list endpoint with gh api --paginate --slurp."""
    raw = subprocess.check_output(
        ["gh", "api", "--paginate", "--slurp", endpoint],
        text=True,
    )
    pages = json.loads(raw)
    items: list[dict] = []
    for page in pages:
        if isinstance(page, list):
            items.extend(page)
    return items


def fetch_releases(repository: str) -> list[dict]:
    """Fetch all releases for repository using paginated GitHub API calls."""
    return fetch_paginated_json(f"repos/{repository}/releases?per_page=100")


def _is_gh_not_found(exc: Exception) -> bool:
    if not isinstance(exc, subprocess.CalledProcessError):
        return False
    text = " ".join(
        str(part) for part in (exc.stderr, exc.stdout, exc.output) if part
    )
    if not text:
        text = str(exc)
    return "HTTP 404" in text or "Not Found" in text


def gh_api_json_retry(
    endpoint: str,
    attempts: int = 3,
    missing_ok: bool = False,
) -> dict | list | None:
    """Fetch an API resource with retries; distinguish 404 from failed lookups."""
    last_exc: Exception | None = None
    for idx in range(attempts):
        try:
            return gh_api_json(endpoint)
        except (subprocess.CalledProcessError, json.JSONDecodeError, OSError) as exc:
            if _is_gh_not_found(exc):
                if missing_ok:
                    return None
                raise TagLookupError(
                    f"GitHub API resource missing for {endpoint}: {exc}"
                ) from exc
            last_exc = exc
            if idx + 1 < attempts:
                time.sleep(2**idx)
    raise TagLookupError(
        f"GitHub API lookup failed for {endpoint}: {last_exc}"
    ) from last_exc


def resolve_tag_commit_sha(repository: str, tag_name: str) -> str | None:
    """Resolve a lightweight or annotated git tag to its target commit SHA.

    Returns None only for a confirmed missing tag; lookup failures raise
    TagLookupError after retries.
    """
    ref = gh_api_json_retry(
        f"repos/{repository}/git/ref/tags/{tag_name}",
        missing_ok=True,
    )
    if ref is None:
        return None
    if not isinstance(ref, dict):
        raise TagLookupError(f"Unexpected tag ref payload for {tag_name}")
    obj = ref.get("object")
    for _ in range(5):
        if not isinstance(obj, dict):
            raise TagLookupError(f"Malformed tag ref object for {tag_name}")
        obj_type = obj.get("type")
        obj_sha = obj.get("sha")
        if obj_type == "commit" and isinstance(obj_sha, str):
            return obj_sha
        if obj_type == "tag" and isinstance(obj_sha, str):
            tag_obj = gh_api_json_retry(f"repos/{repository}/git/tags/{obj_sha}")
            if not isinstance(tag_obj, dict):
                raise TagLookupError(f"Malformed annotated tag payload for {tag_name}")
            obj = tag_obj.get("object")
            continue
        raise TagLookupError(
            f"Unsupported tag object type {obj_type!r} for {tag_name}"
        )
    raise TagLookupError(f"Annotated tag chain too deep for {tag_name}")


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


def fetch_latest_successful_pages_tag(repository: str) -> str | None:
    """Return the highest release version from successful github-pages deployments."""
    try:
        deployments = fetch_paginated_json(
            f"repos/{repository}/deployments?environment=github-pages&per_page=100"
        )
    except (subprocess.CalledProcessError, json.JSONDecodeError, OSError):
        return None
    tags: list[str] = []
    main_deployment_shas: list[str] = []
    for dep in deployments:
        if not isinstance(dep, dict):
            continue
        ref = (dep.get("ref") or "").strip()
        is_tag = bool(RELEASE_TAG_RE.match(ref))
        is_main = ref in ("main", "refs/heads/main")
        if not is_tag and not is_main:
            continue
        statuses_url = dep.get("statuses_url")
        if not isinstance(statuses_url, str) or not statuses_url:
            continue
        statuses = gh_api_json_retry(statuses_url)
        if isinstance(statuses, list) and any(
            isinstance(st, dict) and st.get("state") == "success" for st in statuses
        ):
            if is_tag:
                tags.append(ref)
            else:
                sha = (dep.get("sha") or "").strip()
                if sha:
                    main_deployment_shas.append(sha)
    if main_deployment_shas:
        releases = fetch_releases_with_retry(repository)
        tag_by_sha: dict[str, str] = {}
        for rel in releases:
            if not isinstance(rel, dict) or rel.get("draft") or rel.get("prerelease"):
                continue
            tag = (rel.get("tag_name") or "").strip()
            if not RELEASE_TAG_RE.match(tag):
                continue
            sha = resolve_tag_commit_sha(repository, tag)
            if not sha:
                continue
            existing = tag_by_sha.get(sha)
            if existing is None or semver(tag) > semver(existing):
                tag_by_sha[sha] = tag
        for sha in main_deployment_shas:
            tag = tag_by_sha.get(sha)
            if tag:
                tags.append(tag)
    if not tags:
        return None
    return max(tags, key=semver)


def fetch_releases_with_retry(repository: str, attempts: int = 3) -> list[dict]:
    """Fetch releases with brief backoff retries for transient API failures."""
    last_exc: Exception | None = None
    for idx in range(attempts):
        try:
            return fetch_releases(repository)
        except (subprocess.CalledProcessError, json.JSONDecodeError, OSError) as exc:
            last_exc = exc
            if idx + 1 < attempts:
                time.sleep(2**idx)
    assert last_exc is not None
    raise last_exc


def cmd_pages_guard(args: argparse.Namespace) -> int:
    with open(args.addons_xml, "rb") as fh:
        cand = parse_addon_version(fh.read())
    if not cand:
        print(f"Could not find {ADDON_ID} version in {args.addons_xml}", file=sys.stderr)
        return 1

    is_dispatch = args.is_dispatch or os.environ.get("IS_DISPATCH", "").lower() == "true"

    live_feed_version: str | None = None
    last_pages_tag: str | None = None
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

        if args.repository:
            last_pages_tag = fetch_latest_successful_pages_tag(args.repository)

        if live_feed_version is None and last_pages_tag is None and args.repository:
            releases = fetch_releases(args.repository)
            published_tags = [
                rel["tag_name"]
                for rel in releases
                if not rel.get("draft")
                and not rel.get("prerelease")
                and isinstance(rel.get("tag_name"), str)
            ]

    allow, reason = should_deploy_pages(
        cand, live_feed_version, published_tags, is_dispatch, last_pages_tag=last_pages_tag
    )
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

    try:
        releases = fetch_releases_with_retry(args.repository)
    except (subprocess.CalledProcessError, json.JSONDecodeError, OSError) as exc:
        print(
            f"::warning::Draft release recovery lookup failed for {args.sha}: {exc}",
            file=sys.stderr,
        )
        write_github_output(
            args.output, {"release_created": "false", "recovery_error": "true"}
        )
        return 1

    try:
        found = find_draft_release_for_sha(
            releases,
            args.sha,
            lambda tag: resolve_tag_commit_sha(args.repository, tag),
        )
    except (ValueError, TagLookupError) as exc:
        print(f"::error::{exc}", file=sys.stderr)
        write_github_output(
            args.output, {"release_created": "false", "recovery_error": "true"}
        )
        return 1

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
