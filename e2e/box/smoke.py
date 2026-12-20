#!/usr/bin/env python3
"""Live CoreELEC box smoke tier for jellykodi-rs.

Read-only by default. Against the user's live media box (Homatics Box R 4K
Plus, CoreELEC, Kodi 24/7) this asserts *behavior*, never versions:

  read-only (default):
    * ssh key auth to the box works (non-interactive)
    * JSONRPC.Version answers on the Kodi webserver
    * `systemctl is-active kodi` is active and the jellykodi-rs sidecar is up
    * on-box `STATUS` (Unix-socket IPC read) reports
      online=true, last_error=null, needs_restart=false, plus DELTA-FRESH
      evidence (sane library_gen/widget_gen; non-null last_full_sync is NOT
      required — see the ruling comment at the check)
    * `WIDGET continue_watching` (IPC read) returns an array within a latency
      budget
    * VideoLibrary.GetMovies count is NOT LOWER than the baseline recorded by
      deploy.sh (/storage/backup/jellykodi-e2e-*.baseline, read from the box)
    * no NEW `[jellykodi]` ERROR lines in the Kodi log during the run

  --full / E2E_BOX_FULL=1 (MUTATES PLAYBACK ON THE USER'S TV — opt-in):
    * requires an idle device (nothing already playing), so the test owns the
      session it starts
    * one `mode=play` of an item discovered from the box's own library plays
      (Player.GetProperties), the playing file is correlated to that item, then
      only that player is stopped
    * the daemon confirms a Sessions/Playing/Stopped report for that same item
      and play session reached Jellyfin
      (`reporting_stopped confirmed for <item> psid=<session>` in daemon.log)

The play/stop leg is gated behind --full (or E2E_BOX_FULL=1) so the read-only
subset can run alone (e.g. pre-deploy dry-runs).

Configuration is env-only (public repo — never hardcode addresses/creds):
  BOX_SSH_HOST        Tailscale address of the CoreELEC box (REQUIRED)
  BOX_SSH_USER        SSH user (default: root)
  KODI_RPC_USER / KODI_RPC_PASS
                      Kodi webserver JSON-RPC credentials (REQUIRED unless
                      --skip-rpc; REQUIRED for --full)
  KODI_RPC_PORT       webserver port (default: 8080)
  KODI_RPC_URL        override the JSON-RPC base URL
                      (default: http://$BOX_SSH_HOST:$KODI_RPC_PORT)
  E2E_BOX_FULL=1      same as --full
  E2E_BOX_WIDGET_BUDGET_SECS   widget latency budget (default: 10)

Exit code: 0 when no check FAILed (SKIP is fine), 1 otherwise.
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

ADDON_DATA = "/storage/.kodi/userdata/addon_data/plugin.video.jellykodi"
SOCK_PATH = ADDON_DATA + "/jellykodi.sock"
BOX_LOCK = "/storage/backup/.jellykodi-e2e.lock"
BOX_CLAIM = "/storage/backup/.jellykodi-e2e.rollback-claim"
BOX_MUTEX = "/storage/backup/.jellykodi-e2e.mutex"
DAEMON_LOG = ADDON_DATA + "/daemon.log"
KODI_LOG = "/storage/.kodi/temp/kodi.log"
BACKUP_DIR = "/storage/backup"

SSH_OPTS = [
    "-o", "BatchMode=yes",
    "-o", "ConnectTimeout=5",
    "-o", "ServerAliveInterval=5",
    "-o", "ServerAliveCountMax=3",
]

# On-box helper: send one newline-delimited IPC line to the daemon socket and
# print the reply. Fed to `python3 -` on the box over ssh (argv after `-`).
REMOTE_IPC_PY = r"""
import socket, sys
sock, msg, tmo = sys.argv[1], sys.argv[2], float(sys.argv[3])
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(tmo)
s.connect(sock)
s.sendall(msg.encode("utf-8") + b"\n")
buf = b""
while not buf.endswith(b"\n") and len(buf) < 4 * 1024 * 1024:
    chunk = s.recv(65536)
    if not chunk:
        break
    buf += chunk
sys.stdout.write(buf.decode("utf-8", "replace"))
"""

RESULTS: list[tuple[str, str, str]] = []


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    """Refuse every redirect for credentialed Kodi RPC calls.

    Kodi's RPC endpoint never needs a redirect, and CPython copies the
    ``Authorization`` header onto a redirected request, so following one could
    hand the credentials to another origin.
    """

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


_OPENER = urllib.request.build_opener(_NoRedirect)


def _status_ready(status) -> bool:
    """Daemon startup readiness: online and at least one generation advanced."""
    if not isinstance(status, dict) or status.get("online") is not True:
        return False
    lg, wg = status.get("library_gen"), status.get("widget_gen")

    def sane(v) -> bool:
        return isinstance(v, int) and not isinstance(v, bool) and v >= 0

    return sane(lg) and sane(wg) and (lg >= 1 or wg >= 1)


def check(name: str, ok: bool, detail: str = "", skip: str | None = None) -> bool:
    if skip is not None:
        status = "SKIP"
        detail = skip
    else:
        status = "PASS" if ok else "FAIL"
    print(f"[{status}] {name}" + (f" — {detail}" if detail else ""), flush=True)
    RESULTS.append((status, name, detail))
    return ok


class Box:
    def __init__(self, host: str, user: str):
        self.target = f"{user}@{host}"

    def ssh(self, cmd: str, timeout: float = 30.0, input_text: str | None = None) -> str:
        """Run a remote command non-interactively; return stdout (stripped)."""
        proc = subprocess.run(
            ["ssh", *SSH_OPTS, self.target, cmd],
            capture_output=True, text=True, timeout=timeout, input=input_text,
        )
        if proc.returncode != 0:
            raise RuntimeError(
                f"ssh {cmd!r} exited {proc.returncode}: {proc.stderr.strip() or proc.stdout.strip()}"
            )
        return proc.stdout.strip()

    def ipc(self, mech: str, message: str, timeout: float = 15.0,
            ssh_timeout: float | None = None) -> object:
        """Send one IPC line to the daemon socket via the given on-box tool."""
        allowance = timeout + 10 if ssh_timeout is None else ssh_timeout
        if mech == "python3":
            out = self.ssh(
                f"python3 - {SOCK_PATH} {message!r} {timeout:.0f}",
                timeout=allowance,
                input_text=REMOTE_IPC_PY,
            )
        elif mech == "socat":
            out = self.ssh(
                f"printf '%s\\n' {message!r} | socat -T {timeout:.0f} - 'UNIX-CONNECT:{SOCK_PATH}'",
                timeout=allowance,
            )
        elif mech == "nc":
            out = self.ssh(
                f"printf '%s\\n' {message!r} | nc -U -w {timeout:.0f} '{SOCK_PATH}'",
                timeout=allowance,
            )
        else:
            raise ValueError(f"unknown ipc mechanism {mech!r}")
        return json.loads(out.splitlines()[-1] if out.strip() else "")


class KodiRpc:
    def __init__(self, base_url: str, user: str, password: str):
        self.url = base_url.rstrip("/") + "/jsonrpc"
        self.auth = "Basic " + base64.b64encode(f"{user}:{password}".encode()).decode()
        self._id = 0

    def call(self, method: str, params=None):
        self._id += 1
        payload = {"jsonrpc": "2.0", "id": self._id, "method": method}
        if params is not None:
            payload["params"] = params
        req = urllib.request.Request(
            self.url,
            data=json.dumps(payload).encode(),
            headers={"Content-Type": "application/json", "Authorization": self.auth},
        )
        with _OPENER.open(req, timeout=30) as resp:
            body = json.loads(resp.read().decode())
        if "error" in body:
            raise RuntimeError(f"{method}: {body['error']}")
        return body.get("result")


def wait_until(desc: str, timeout: float, fn, interval: float = 1.0):
    """Poll fn() until truthy; raise TimeoutError with the last value."""
    deadline = time.monotonic() + timeout
    last = None
    while True:
        try:
            last = fn()
            if last:
                return last
        except Exception as exc:  # noqa: BLE001 - keep polling, report at the end
            last = exc
        if time.monotonic() >= deadline:
            raise TimeoutError(f"{desc}: not reached within {timeout:.0f}s (last: {last!r})")
        time.sleep(interval)


def log_size(box: Box, path: str) -> int:
    try:
        out = box.ssh(f"wc -c < '{path}' 2>/dev/null || echo 0")
        return int(out.strip().split()[0] or 0)
    except (RuntimeError, ValueError, IndexError):
        return 0


def log_new_bytes(box: Box, path: str, offset: int) -> str:
    """Bytes appended to `path` since `offset` (whole file if it shrank)."""
    size = log_size(box, path)
    if size >= offset:
        return box.ssh(f"tail -c +{offset + 1} '{path}' 2>/dev/null || true")
    return box.ssh(f"cat '{path}' 2>/dev/null || true")


def playing_file_item_id(file_url: str) -> str:
    """Return the exact item id encoded in a playing file URL, or ``""``.

    Plugin URLs carry the id in the ``id`` query parameter; resolved stream
    URLs carry it as the ``/Videos/<id>/...`` path segment (matched
    case-insensitively while preserving the original id casing). Compare the
    parsed value exactly, never by substring: item id ``1`` must not match
    ``10``.
    """
    if not file_url:
        return ""
    parts = urllib.parse.urlsplit(file_url)
    query_ids = urllib.parse.parse_qs(parts.query).get("id") or []
    if query_ids:
        return query_ids[0]
    marker = "/videos/"
    lowered = parts.path.lower()
    if marker in lowered:
        start = lowered.index(marker) + len(marker)
        return urllib.parse.unquote(parts.path[start:].split("/", 1)[0])
    return ""


def started_event_item_id(line: str) -> str:
    """Return ``item=<id>`` from a daemon ``event=started`` log line, or ``""``."""
    tokens = line.split()
    if "event=started" not in tokens:
        return ""
    for token in tokens:
        if token.startswith("item="):
            return token[len("item="):]
    return ""


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--full", action="store_true",
                    help="also run the play/stop round trip (mutates playback on the user's TV)")
    ap.add_argument("--skip-rpc", action="store_true",
                    help="skip JSON-RPC-based checks instead of failing when creds are unavailable")
    ap.add_argument("--host", default=os.environ.get("BOX_SSH_HOST", ""),
                    help="box address (default: $BOX_SSH_HOST)")
    ap.add_argument("--user", default=os.environ.get("BOX_SSH_USER", "root"))
    ap.add_argument("--jsonrpc-url", default=os.environ.get("KODI_RPC_URL", ""))
    ap.add_argument("--widget-budget", type=float,
                    default=float(os.environ.get("E2E_BOX_WIDGET_BUDGET_SECS", "10")))
    ap.add_argument("--status-timeout", type=float, default=90.0,
                    help="bounded retry window for the daemon to report ready "
                         "(covers the default 80s startup widget prime)")
    ap.add_argument("--play-timeout", type=float, default=30.0)
    ap.add_argument("--stop-timeout", type=float, default=60.0)
    args = ap.parse_args()

    full = args.full or os.environ.get("E2E_BOX_FULL", "") == "1"
    host = args.host or ap.error("BOX_SSH_HOST is not set and --host was not given")
    rpc_user = os.environ.get("KODI_RPC_USER", "")
    rpc_pass = os.environ.get("KODI_RPC_PASS", "")
    rpc_url = args.jsonrpc_url or "http://%s:%s" % (host, os.environ.get("KODI_RPC_PORT", "8080"))

    if full and (args.skip_rpc or not rpc_user or not rpc_pass):
        ap.error("--full requires KODI_RPC_USER/KODI_RPC_PASS (it discovers and plays a library item over JSON-RPC)")

    box = Box(host, args.user)
    rpc = KodiRpc(rpc_url, rpc_user, rpc_pass)
    rpc_skip_reason = None
    if args.skip_rpc:
        rpc_skip_reason = "skipped on request (--skip-rpc)"

    def rpc_blocked(name: str) -> bool:
        """Mark an RPC-dependent check SKIP/FAIL when creds are unavailable.

        Returns True when the check was handled and must not run."""
        if rpc_skip_reason:
            check(name, False, skip=rpc_skip_reason)
            return True
        if not rpc_user or not rpc_pass:
            check(name, False, "KODI_RPC_USER/KODI_RPC_PASS not set (export them, or pass --skip-rpc)")
            return True
        return False

    print(f"[smoke] target={args.user}@{host} mode={'full' if full else 'read-only'}", flush=True)

    # ---- preflight: non-interactive SSH key auth ------------------------
    try:
        box.ssh("echo ok")
        check("ssh.key_auth", True, "BatchMode ssh succeeded")
    except (RuntimeError, subprocess.TimeoutExpired) as exc:
        check("ssh.key_auth", False, str(exc))
        _summarize()
        return 1

    # snapshot the Kodi log offset up-front so "new ERROR lines" means
    # "appended during this smoke run"
    kodi_log_off = log_size(box, KODI_LOG)

    # ---- JSON-RPC liveness ---------------------------------------------
    if not rpc_blocked("rpc.JSONRPC.Version"):
        try:
            ver = rpc.call("JSONRPC.Version")
            check("rpc.JSONRPC.Version", bool(ver),
                  f"version={ver.get('version') if isinstance(ver, dict) else ver}")
        except (RuntimeError, OSError, urllib.error.URLError) as exc:
            check("rpc.JSONRPC.Version", False, str(exc))

    # ---- Kodi unit + sidecar process ------------------------------------
    try:
        active = box.ssh("systemctl is-active kodi")
        check("box.kodi_service_active", active.strip() == "active", f"is-active={active.strip()!r}")
    except (RuntimeError, subprocess.TimeoutExpired) as exc:
        check("box.kodi_service_active", False, str(exc))

    try:
        pids = box.ssh("pgrep -f '[j]ellykodi-rs' || true")
        check("box.sidecar_running", bool(pids.strip()), f"{len(pids.split())} pid(s)")
    except (RuntimeError, subprocess.TimeoutExpired) as exc:
        check("box.sidecar_running", False, str(exc))

    # ---- on-box STATUS over the IPC socket ------------------------------
    mech_note = ""
    status = None
    mech = None
    probe = box.ssh("for c in python3 socat nc; do command -v $c >/dev/null 2>&1 && echo $c; done || true")
    available = [m for m in ("python3", "socat", "nc") if m in probe.split()]
    if available:
        # A tool exists, so a broken socket must fail the smoke (a PID and a
        # historical log line do not establish working IPC or widgets). Poll
        # until the daemon is actually READY (online + fresh generations) or
        # the deadline expires; every attempt is bounded by the time remaining.
        deadline = time.monotonic() + args.status_timeout
        last_status = None
        last_mech = None
        while time.monotonic() < deadline:
            for candidate in available:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                try:
                    got = box.ipc(
                        candidate, "STATUS",
                        timeout=max(1.0, min(15.0, remaining - 1.0)),
                        ssh_timeout=max(1.0, remaining),
                    )
                    if time.monotonic() > deadline:
                        mech_note = (f"{candidate}: reply after the "
                                     f"{args.status_timeout:.0f}s window")
                        continue
                    if isinstance(got, dict) and "online" in got:
                        last_status, last_mech = got, candidate
                        if _status_ready(got):
                            status, mech = got, candidate
                            break
                        mech_note = (
                            f"{candidate}: not ready "
                            f"(library_gen={got.get('library_gen')!r}, "
                            f"widget_gen={got.get('widget_gen')!r})"
                        )
                    else:
                        mech_note = f"{candidate}: non-STATUS reply"
                except Exception as exc:  # noqa: BLE001 - try the next mechanism
                    mech_note = f"{candidate}: {exc}"
            if status is not None:
                break
            time.sleep(min(1.0, max(0.0, deadline - time.monotonic())))
        if status is None and last_status is not None:
            # Keep the last reply so the readiness checks fail with specifics.
            status, mech = last_status, last_mech
        if status is None:
            detail = (f"STATUS unavailable via {', '.join(available)} within "
                      f"{args.status_timeout:.0f}s ({mech_note})")
            for name in ("ipc.status_online", "ipc.status_delta_fresh",
                         "ipc.status_no_error", "ipc.needs_restart_false",
                         "widget.continue_watching"):
                check(name, False, detail)
    else:
        # Explicitly supported no-tool case (a box without python3/socat/nc):
        # read-only diagnostics may skip the IPC assertions and fall back to
        # daemon-aliveness evidence, but the full release smoke requires them.
        reason = ("no on-box tool can talk to the Unix socket "
                  "(python3/socat/nc -U all absent)")
        for name in ("ipc.status_online", "ipc.status_delta_fresh",
                     "ipc.status_no_error", "ipc.needs_restart_false",
                     "widget.continue_watching"):
            if full:
                check(name, False, reason + " — required for the full smoke")
            else:
                check(name, False, skip=reason + " — falling back to "
                                       "daemon-aliveness (pgrep + daemon.log tail)")
        try:
            tail = box.ssh(f"tail -n 5 '{DAEMON_LOG}' 2>/dev/null || true")
            check("fallback.daemon_log_readable", bool(tail), "daemon.log tail ok")
        except (RuntimeError, subprocess.TimeoutExpired) as exc:
            check("fallback.daemon_log_readable", False, str(exc))
    if status is not None:
        check("ipc.status_online", status.get("online") is True,
              f"mech={mech} online={status.get('online')!r}")
        # Ruling (task 15 fix): the brief's non-null `last_full_sync` assertion
        # is DROPPED — the daemon sets it only when a FULL sync completes in its
        # lifetime (src/sync/mod.rs), and a deploy restart runs delta catch-up
        # only, so it stays null. Assert DELTA-FRESH evidence instead: sane
        # library_gen/widget_gen (the startup widget prime makes widget_gen>=1
        # whenever the daemon is healthy) plus the live widget check below.
        lg, wg = status.get("library_gen"), status.get("widget_gen")

        def _sane_gen(v) -> bool:
            return isinstance(v, int) and not isinstance(v, bool) and v >= 0

        check("ipc.status_delta_fresh",
              _sane_gen(lg) and _sane_gen(wg) and (lg >= 1 or wg >= 1),
              f"mech={mech} library_gen={lg!r} widget_gen={wg!r}")
        check("ipc.status_no_error", status.get("last_error") is None,
              f"mech={mech} last_error={'null' if status.get('last_error') is None else repr(str(status.get('last_error'))[:120])}")
        check("ipc.needs_restart_false", status.get("needs_restart") is False,
              f"mech={mech} needs_restart={status.get('needs_restart')!r}")

        # ---- WIDGET continue_watching latency --------------------------
        t0 = time.monotonic()
        try:
            widget = box.ipc(mech, "WIDGET continue_watching")
            elapsed = time.monotonic() - t0
            ok = isinstance(widget, list) and elapsed <= args.widget_budget
            check("widget.continue_watching", ok,
                  f"type={'array' if isinstance(widget, list) else type(widget).__name__} "
                  f"items={len(widget) if isinstance(widget, list) else '-'} "
                  f"in {elapsed:.2f}s (budget {args.widget_budget:.0f}s)")
        except Exception as exc:  # noqa: BLE001
            check("widget.continue_watching", False, str(exc))

    # ---- movie count vs deploy.sh baseline ------------------------------
    if not rpc_blocked("library.movies_vs_baseline"):
        try:
            res = rpc.call("VideoLibrary.GetMovies", {"properties": ["title"]}) or {}
            count = (res.get("limits") or {}).get("total")
            if count is None:
                count = len(res.get("movies") or [])
            deploy_id = os.environ.get("E2E_DEPLOY_ID", "")
            if deploy_id and not re.fullmatch(r"[A-Za-z0-9._-]+", deploy_id):
                check("library.movies_vs_baseline", False, "invalid E2E_DEPLOY_ID")
            else:
                if deploy_id:
                    # Bind the baseline to this deployment, so an overlapping
                    # run's baseline cannot certify this one.
                    candidate = f"{BACKUP_DIR}/jellykodi-e2e-{deploy_id}/baseline"
                    baseline_file = box.ssh(
                        f"test -f '{candidate}' && echo '{candidate}' || true"
                    ).strip()
                else:
                    baseline_file = box.ssh(
                        f"ls -1d {BACKUP_DIR}/jellykodi-e2e-*/baseline 2>/dev/null | sort | tail -n1 || true"
                    ).strip()
                if not baseline_file:
                    if deploy_id:
                        # A named deployment must have published its baseline;
                        # a skip here would let smoke pass without checking it.
                        check("library.movies_vs_baseline", False,
                              f"baseline for deployment {deploy_id or 'unset'} is missing "
                              f"at {BACKUP_DIR}/jellykodi-e2e-{deploy_id}/baseline; "
                              f"current count={count}")
                    else:
                        check("library.movies_vs_baseline", False,
                              skip=f"no {BACKUP_DIR}/jellykodi-e2e-*/baseline on the box "
                                   f"(standalone run, no E2E_DEPLOY_ID); current count={count}")
                else:
                    baseline = int(box.ssh(f"cat '{baseline_file}'").strip())
                    check("library.movies_vs_baseline", count >= baseline,
                          f"count={count} baseline={baseline} ({os.path.basename(baseline_file)})")
        except (RuntimeError, ValueError, OSError, urllib.error.URLError) as exc:
            check("library.movies_vs_baseline", False, str(exc))

    # ---- full mode: play/stop round trip --------------------------------
    if full:
        daemon_log_off = log_size(box, DAEMON_LOG)
        playerid = None
        opened = False
        target_item_id = ""
        psid = ""
        active_before = []
        try:
            # The play/stop leg owns the device for its duration: if anything
            # is already playing, its state can be mistaken for ours and the
            # cleanup below must not stop it.
            active_before = rpc.call("Player.GetActivePlayers") or []
            check("play.device_idle", not active_before,
                  f"{len(active_before)} active player(s) before the test")
            if active_before:
                raise RuntimeError(
                    "device is already playing; the smoke test only owns playback it starts"
                )

            # resume/playcount are queried with the same call so an unplayed
            # (zero-resume) item can be preferred: an in-progress item opens
            # the shim's modal RESUME prompt on the live TV and the player
            # wait below would expire.
            res = rpc.call("VideoLibrary.GetMovies",
                           {"properties": ["file", "resume", "playcount"]}) or {}
            movies = res.get("movies") or []
            candidates = [m for m in movies if "mode=play&id=" in (m.get("file") or "")]

            def resume_pos(m):
                return (m.get("resume") or {}).get("position") or 0

            unplayed = [m for m in candidates
                        if resume_pos(m) == 0 and not (m.get("playcount") or 0)]
            zero_resume = [m for m in candidates if resume_pos(m) == 0]
            target = next(iter(unplayed or zero_resume or candidates), None)
            check("play.library_item_discovered", target is not None,
                  f"{len(movies)} movie(s) in library")
            if target is not None:
                # target["file"] is the sticky plugin://...mode=play&id=... URL the
                # sync wrote into the Kodi DB — no ids/titles logged.  resume=false
                # makes default.py's resolve_play start at 0 and skip its modal
                # RESUME prompt.
                play_file = target["file"]
                target_item_id = playing_file_item_id(play_file)
                if "resume=" not in play_file:
                    play_file += "&resume=false" if "?" in play_file else "?resume=false"
                opened = rpc.call("Player.Open", {"item": {"file": play_file}}) == "OK"
                check("play.Player.Open", opened, f"result={'OK' if opened else 'not OK'}")

                def active_video_player():
                    nonlocal playerid
                    for p in rpc.call("Player.GetActivePlayers") or []:
                        if p.get("type") == "video":
                            playerid = p.get("playerid")
                            return playerid is not None
                    return False

                wait_until("video player active", args.play_timeout, active_video_player)

                def playing_props():
                    p = rpc.call("Player.GetProperties",
                                 {"playerid": playerid, "properties": ["type", "speed", "totaltime"]})
                    return p if p.get("type") == "video" and p.get("speed") == 1 else None

                props = wait_until("player reporting a playing video",
                                   args.play_timeout, playing_props)
                check("play.GetProperties.playing",
                      props.get("type") == "video" and props.get("speed") == 1,
                      f"type={props.get('type')!r} speed={props.get('speed')!r}")

                # Correlate the playing file with the item this test opened:
                # any other video started by a viewer must not certify it.
                item = (rpc.call("Player.GetItem",
                                 {"playerid": playerid, "properties": ["file"]})
                        or {}).get("item") or {}
                played_file = item.get("file") or ""
                correlated = (
                    bool(target_item_id)
                    and playing_file_item_id(played_file) == target_item_id
                )
                check("play.opened_item_playing", correlated,
                      "playing file references the opened item" if correlated
                      else "playing file does not reference the opened item")

                # Capture THIS run's play session from the daemon's started
                # event. The stop confirmation is then matched to the session,
                # so an earlier report for the same item cannot satisfy it.
                def started_session():
                    nonlocal psid
                    for line in log_new_bytes(box, DAEMON_LOG, daemon_log_off).splitlines():
                        if not target_item_id or started_event_item_id(line) != target_item_id:
                            continue
                        match = re.search(r"psid=(\S+)", line)
                        if match and match.group(1):
                            psid = match.group(1)
                            return True
                    return False

                try:
                    wait_until("started event for the opened item",
                               args.play_timeout, started_session, interval=0.25)
                    check("play.started_session", True,
                          "daemon.log recorded the opened item's play session")
                except (TimeoutError, RuntimeError) as exc:
                    check("play.started_session", False, str(exc))
        except (RuntimeError, TimeoutError, OSError, urllib.error.URLError) as exc:
            check("play.round_trip", False, str(exc))
        finally:
            # Stop only playback this test still owns. The idle check describes
            # the state BEFORE Player.Open; a viewer or another app may have
            # replaced our video since, so re-check the current item first and
            # never fall back to stopping an arbitrary player.
            if opened:
                if playerid is None:
                    check("play.cleanup_owned_player", False,
                          "no player id was observed; left playback running")
                else:
                    try:
                        current = (rpc.call(
                            "Player.GetItem",
                            {"playerid": playerid, "properties": ["file"]},
                        ) or {}).get("item") or {}
                        current_file = current.get("file") or ""
                    except Exception as exc:  # noqa: BLE001 - ownership unproven
                        current_file = ""
                        detail = f"ownership check failed; left playback running ({exc})"
                    else:
                        detail = ""
                    if (current_file and target_item_id
                            and playing_file_item_id(current_file) == target_item_id):
                        try:
                            rpc.call("Player.Stop", {"playerid": playerid})
                            check("play.cleanup_owned_player", True,
                                  "stopped the player this test started")
                        except Exception as exc:  # noqa: BLE001 - report it
                            check("play.cleanup_owned_player", False,
                                  f"could not stop the owned player ({exc})")
                    else:
                        check("play.cleanup_owned_player", False,
                              detail or "current playback is not the test video; left it running")

        # Sessions/Playing/Stopped reaching Jellyfin is observable as the
        # daemon's `reporting_stopped confirmed for <item> psid=<session>`
        # line (src/ipc.rs -> reporting_stopped -> 204 from the server). Match
        # both the opened item AND this run's play session, so an unrelated or
        # earlier report cannot certify the round trip.
        try:
            needle = f"reporting_stopped confirmed for {target_item_id} psid={psid} "

            def stop_reported():
                return bool(target_item_id and psid) and needle in log_new_bytes(
                    box, DAEMON_LOG, daemon_log_off)

            wait_until("Sessions/Playing/Stopped report confirmed for the opened session",
                       args.stop_timeout, stop_reported, interval=2.0)
            check("play.stop_reported_to_jellyfin", True,
                  "daemon.log confirmed the opened item's session stop report")
        except (TimeoutError, RuntimeError) as exc:
            check("play.stop_reported_to_jellyfin", False, str(exc))

    # ---- Kodi log: no NEW [jellykodi] ERROR lines -----------------------
    try:
        new_log = log_new_bytes(box, KODI_LOG, kodi_log_off)
        offenders = [ln for ln in new_log.splitlines()
                     if "[jellykodi]" in ln and "ERROR" in ln]
        check("log.no_new_jellykodi_errors", not offenders,
              f"{len(offenders)} new ERROR line(s) since smoke start"
              + (f"; first: {offenders[0][:120]}" if offenders else ""))
    except (RuntimeError, subprocess.TimeoutExpired) as exc:
        check("log.no_new_jellykodi_errors", False, str(exc))

    # A passing smoke releases the lock deploy retained; a failing smoke keeps
    # it so rollback can take over. The release result counts in the summary.
    if not any(status == "FAIL" for status, _, _ in RESULTS):
        release_inherited_box_lock(box)
    return _summarize()


def release_inherited_box_lock(box: Box) -> None:
    """Release the box lock deploy.sh retained for this smoke run.

    Only the automated paths set E2E_HOLD_LOCK_FOR_SMOKE. A failed smoke keeps
    the lock, and rollback takes over the same-owner lock.
    """
    if os.environ.get("E2E_HOLD_LOCK_FOR_SMOKE") != "1":
        return
    deploy_id = os.environ.get("E2E_DEPLOY_ID", "")
    token = os.environ.get("E2E_DEPLOY_TOKEN", "")
    if not (re.fullmatch(r"[A-Za-z0-9._-]+", deploy_id) and
            re.fullmatch(r"[A-Za-z0-9._-]+", token)):
        check("box.lock_released", False,
              "E2E_DEPLOY_ID/E2E_DEPLOY_TOKEN missing or invalid; box lock left held")
        return
    owner = f"{deploy_id}:{token}"
    pending = f"{BACKUP_DIR}/jellykodi-e2e-{deploy_id}/qualification-pending"
    try:
        out = box.ssh(
            f"exec 9>>'{BOX_MUTEX}'; "
            f"i=0; while ! flock -n 9; do i=$((i+1)); "
            f"if [ \"$i\" -ge 5 ]; then echo lock-timeout; exit 0; fi; sleep 1; done; "
            f"if [ -d '{BOX_LOCK}' ]; then echo legacy; "
            f"elif [ -f '{BOX_CLAIM}' ]; then echo claim-active; "
            f"elif [ -f '{BOX_LOCK}' ]; then "
            f"if [ \"$(cat '{BOX_LOCK}' 2>/dev/null)\" != '{owner}' ]; then echo foreign; exit 0; fi; "
            f"if [ -f '{pending}' ]; then "
            f"if [ \"$(cat '{pending}' 2>/dev/null)\" != '{owner}' ]; then echo foreign; exit 0; fi; "
            f"if ! rm -f '{pending}'; then echo pending-remove-failed; exit 0; fi; "
            f"fi; "
            f"if rm -f '{BOX_LOCK}'; then echo released; "
            f"else echo release-failed; exit 1; fi; "
            f"else "
            f"if [ -f '{pending}' ]; then "
            f"if [ \"$(cat '{pending}' 2>/dev/null)\" != '{owner}' ]; then echo foreign; exit 0; fi; "
            f"if ! rm -f '{pending}'; then echo pending-remove-failed; exit 0; fi; "
            f"fi; echo absent; "
            f"fi"
        )
    except (RuntimeError, subprocess.TimeoutExpired) as exc:
        check("box.lock_released", False, f"could not release the box lock: {exc}")
        return
    state = next(
        (line for line in reversed(out.splitlines())
         if line in ("released", "absent", "foreign", "claim-active", "legacy",
                     "lock-timeout", "pending-remove-failed")),
        "foreign",
    )
    if state == "released":
        check("box.lock_released", True, "box lock released")
    elif state == "absent":
        check("box.lock_released", True, "no box lock was held")
    elif state == "claim-active":
        check("box.lock_released", False,
              "a rollback claim is active; left the box lock for it")
    elif state == "legacy":
        check("box.lock_released", False,
              "a legacy lock directory exists; remove it after confirming it is stale")
    elif state == "lock-timeout":
        check("box.lock_released", False,
              "timed out waiting for the box lock mutex; retry the release")
    elif state == "pending-remove-failed":
        check("box.lock_released", False,
              "could not remove the pending qualification marker; the lock is left held")
    else:
        check("box.lock_released", False,
              "box lock is held by a different invocation; remove it after confirming it is stale")


def _summarize() -> int:
    failed = [name for status, name, _ in RESULTS if status == "FAIL"]
    skipped = [name for status, name, _ in RESULTS if status == "SKIP"]
    passed = len([s for s, _, _ in RESULTS if s == "PASS"])
    print(f"[smoke] {passed} passed, {len(failed)} failed, {len(skipped)} skipped", flush=True)
    if failed:
        print(f"[smoke] FAILED: {', '.join(failed)}", flush=True)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
