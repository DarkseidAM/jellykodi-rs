#!/usr/bin/env bash
# Real-Kodi container tier (Task 14).
#
# Builds the tier image, hosts the fake Jellyfin on the HOST, runs Kodi in
# Docker with `--network host` (the sidecar in the container reaches the fake
# on the loopback; this host's driver reaches Kodi's JSON-RPC at 127.0.0.1:8080),
# waits (bounded) for JSONRPC.Version, then drives drive.py against real Kodi.
#
# Teardown discipline: the container and the fake process are torn down on
# EVERY exit path (trap). Nothing outside the distinctly-named image/container
# below is touched — the machine's production Docker stack is left alone.
#
# Usage (from anywhere; CI runs it from the repo root after `cargo build`):
#   bash e2e/kodi_container/run.sh

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
IMAGE="${JELLYKODI_E2E_IMAGE:-jellykodi-e2e-kodi}"
CONTAINER="${JELLYKODI_E2E_CONTAINER:-jellykodi-e2e-kodi}"
KODI_PORT="${JELLYKODI_E2E_KODI_PORT:-8080}"
KODI_URL="${JELLYKODI_E2E_KODI_URL:-http://127.0.0.1:${KODI_PORT}}"
BOOT_TIMEOUT="${JELLYKODI_E2E_BOOT_TIMEOUT:-240}"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/jellykodi-e2e-kodi.XXXXXX")"
GATE="$WORK/sync.gate"
FAKE_PID=""

log() { printf '[kodi-container] %s\n' "$*"; }
die() { printf '[kodi-container] FATAL: %s\n' "$*" >&2; exit 1; }

dump_kodi_state() {
  log "---- container status ----"
  docker ps -a --filter "name=^${CONTAINER}$" --format '{{.ID}} {{.Status}}' || true
  log "---- kodi stdout/stderr tail (in-container) ----"
  docker exec "$CONTAINER" tail -n 40 /root/kodi-stdout.log 2>/dev/null \
    || docker logs --tail 40 "$CONTAINER" 2>&1 || true
  log "---- kodi.log tail ----"
  if ! docker exec "$CONTAINER" tail -n 80 /root/.kodi/temp/kodi.log 2>/dev/null; then
    docker cp "$CONTAINER:/root/.kodi/temp/kodi.log" "$WORK/kodi.log" >/dev/null 2>&1 \
      && tail -n 80 "$WORK/kodi.log" 2>/dev/null \
      || log "(no kodi.log captured)"
  fi
  log "---- kodi crash reports ----"
  docker exec "$CONTAINER" sh -c 'tail -n 30 /root/kodi_crashlog-*.log 2>/dev/null' || true
  log "---- sidecar daemon.log tail ----"
  docker exec "$CONTAINER" tail -n 40 \
    /root/.kodi/userdata/addon_data/plugin.video.jellykodi/daemon.log 2>/dev/null || true
}

cleanup() {
  local rc=$?
  trap - EXIT
  set +e
  log "teardown: removing container $CONTAINER (if any)"
  docker rm -f "$CONTAINER" >/dev/null 2>&1
  if [ -n "$FAKE_PID" ]; then
    log "teardown: stopping fake Jellyfin (pid $FAKE_PID)"
    kill "$FAKE_PID" 2>/dev/null
    for _ in $(seq 1 20); do
      kill -0 "$FAKE_PID" 2>/dev/null || break
      sleep 0.25
    done
    kill -9 "$FAKE_PID" 2>/dev/null
  fi
  rm -rf "$WORK"
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# ---- preconditions -------------------------------------------------------
[ -f "$REPO_ROOT/target/debug/jellykodi-rs" ] \
  || die "target/debug/jellykodi-rs missing — run 'cargo build' in $REPO_ROOT first"
command -v docker >/dev/null || die "docker not available"
command -v python3 >/dev/null || die "python3 not available"
python3 -c "import aiohttp" 2>/dev/null \
  || die "aiohttp missing — pip install -r e2e/requirements.txt"

# --network host shares this host's network namespace: Kodi's webserver binds
# the JSON-RPC port here. Fail early (with a hint) if it is already taken —
# this machine may run other services on 8080.
if ! python3 - "$KODI_PORT" <<'PY'
import socket
import sys

sock = socket.socket()
sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
try:
    sock.bind(("127.0.0.1", int(sys.argv[1])))
except OSError:
    sys.exit(1)
finally:
    sock.close()
PY
then
  die "TCP port $KODI_PORT is already in use on this host — set JELLYKODI_E2E_KODI_PORT to a free port (and JELLYKODI_E2E_KODI_URL to match if overridden)"
fi

# ---- build the tier image ------------------------------------------------
# Slim build context: only what the Dockerfile COPYs. The repo root carries a
# multi-GB cargo target/ that must never be shipped as a build context.
log "building image $IMAGE"
CTX="$WORK/ctx"
mkdir -p "$CTX/target/debug"
cp -a "$REPO_ROOT/plugin.video.jellykodi" "$CTX/plugin.video.jellykodi"
cp -a "$REPO_ROOT/repository.jellykodi" "$CTX/repository.jellykodi"
cp "$REPO_ROOT/target/debug/jellykodi-rs" "$CTX/target/debug/jellykodi-rs"
docker build -f "$REPO_ROOT/e2e/kodi_container/Dockerfile" -t "$IMAGE" "$CTX"

# ---- start the fake Jellyfin on the host ---------------------------------
# Started AFTER the image build so the sync gate below (held until drive.py has
# observed the pre-swap empty library) can never expire during a slow first
# build. The python snippet below (helper code lives in this file) hosts
# e2e.fakejellyfin.app.start_fake(e2e.fixtures.library.build_library()) on an
# event loop and patches the fake BEFORE start_fake so its routes bind:
#   - video_stream serves a real playable video (pure-stdlib uncompressed AVI;
#     the stock fake serves 7 junk bytes, which real Kodi cannot play) so
#     Player.Open can report a playing video;
#   - the Items-family handlers hold until the sync gate file appears, so
#     drive.py deterministically observes the pre-swap empty library that real
#     Kodi already holds open, then releases the first full sync and watches
#     the staging swap land into that same open DB.
log "starting fake Jellyfin on the host"
python3 - "$REPO_ROOT" "$WORK/fake.url" "$GATE" <<'PY' &
import asyncio
import os
import pathlib
import struct
import sys

repo_root, url_file, gate_file = sys.argv[1], sys.argv[2], sys.argv[3]
sys.path.insert(0, repo_root)

from e2e.fakejellyfin import app as fapp  # noqa: E402
from e2e.fixtures.library import build_library  # noqa: E402


def build_avi(width=32, height=24, fps=25, seconds=120) -> bytes:
    """Minimal uncompressed (BGR24) AVI — decode-verified with ffmpeg."""
    row_padded = (width * 3 + 3) & ~3
    frame_size = row_padded * height
    nframes = fps * seconds

    def chunk(fourcc: bytes, data: bytes) -> bytes:
        if len(data) % 2:
            data += b"\x00"
        return fourcc + struct.pack("<I", len(data)) + data

    def lst(fourcc: bytes, data: bytes) -> bytes:
        return chunk(b"LIST", fourcc + data)

    frames = bytearray()
    for n in range(nframes):
        base = (n * 3) & 0xFF
        row = bytearray()
        for x in range(width):
            row += bytes(((base + x * 2) & 0xFF, (base + 128) & 0xFF, (x * 4) & 0xFF))
        row += b"\x00" * (row_padded - len(row))
        frames += chunk(b"00dc", bytes(row) * height)

    avih = struct.pack(
        "<10I",
        1_000_000 // fps, frame_size * fps, 0, 0x10,
        nframes, 0, 1, frame_size, width, height,
    ) + b"\x00" * 16
    strh = (
        b"vidsDIB "
        + struct.pack(
            "<IHH8I4h",
            0, 0, 0, 0, 1, fps, 0, nframes, frame_size, 0xFFFFFFFF, 0,
            0, 0, width, height,
        )
    )
    strf = struct.pack(
        "<IiiHHIIiiII",
        40, width, height, 1, 24, 0, frame_size, 0, 0, 0, 0,
    )
    hdrl = lst(
        b"hdrl",
        chunk(b"avih", avih) + lst(b"strl", chunk(b"strh", strh) + chunk(b"strf", strf)),
    )
    idx = bytearray()
    offset = 4
    for _ in range(nframes):
        idx += struct.pack("<4sIII", b"00dc", 0x10, offset, frame_size)
        offset += 8 + frame_size + (frame_size % 2)
    movi = lst(b"movi", bytes(frames))
    body = b"AVI " + hdrl + movi + chunk(b"idx1", bytes(idx))
    return b"RIFF" + struct.pack("<I", len(body)) + body


AVI = build_avi()


async def playable_video_stream(request):
    from aiohttp import web

    return web.Response(body=AVI, content_type="video/x-msvideo")


fapp.video_stream = playable_video_stream

GATE_MAX_WAIT = 900.0  # safety cap: never hold a request forever


async def wait_gate() -> None:
    loop = asyncio.get_event_loop()
    deadline = loop.time() + GATE_MAX_WAIT
    while not os.path.exists(gate_file):
        if loop.time() >= deadline:
            return
        await asyncio.sleep(0.1)


def gated(orig):
    async def handler(request):
        await wait_gate()
        return await orig(request)

    return handler


for _name in (
    "user_items",
    "user_items_latest",
    "user_item_detail",
    "user_items_resume",
    "shows_next_up",
    "show_episodes",
    "persons",
):
    setattr(fapp, _name, gated(getattr(fapp, _name)))


async def main() -> None:
    fake = await fapp.start_fake(build_library())
    pathlib.Path(url_file).write_text(fake.base_url + "\n", encoding="utf-8")
    await asyncio.Event().wait()  # run until run.sh tears us down


asyncio.run(main())
PY
FAKE_PID=$!

log "waiting for the fake to report its base URL"
for _ in $(seq 1 60); do
  [ -s "$WORK/fake.url" ] && break
  kill -0 "$FAKE_PID" 2>/dev/null || die "fake Jellyfin died during startup"
  sleep 0.5
done
[ -s "$WORK/fake.url" ] || die "fake Jellyfin never reported a base URL"
FAKE_URL="$(head -n 1 "$WORK/fake.url" | tr -d '[:space:]')"
log "fake Jellyfin at $FAKE_URL (pid $FAKE_PID)"

# ---- guisettings override (JSON-RPC port knob) + sidecar config.json ------
# Same content as the Dockerfile's baked guisettings.xml, with the JSON-RPC
# port substituted (default 8080; JELLYKODI_E2E_KODI_PORT for hosts whose
# 8080 is taken — --network host binds into this host's netns).
cat > "$WORK/guisettings.xml" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<settings version="2">
    <setting id="audiooutput.audiodevice">ALSA:default</setting>
    <setting id="audiooutput.passthrough">false</setting>
    <setting id="services.upnp">false</setting>
    <setting id="services.webserver">true</setting>
    <setting id="services.webserverauthentication">false</setting>
    <setting id="services.webserverport">${KODI_PORT}</setting>
    <setting id="services.webserverssl">false</setting>
    <setting id="services.zeroconf">false</setting>
    <viewstates/>
    <resolutions>
        <resolution>
            <description>1280x720</description>
            <pixelratio>1.000000</pixelratio>
            <refreshrate>60.000</refreshrate>
        </resolution>
    </resolutions>
</settings>
EOF

cat > "$WORK/config.json" <<EOF
{
  "server_url": "$FAKE_URL",
  "user_id": "jf-user-e2e",
  "access_token": "jf-token-e2e",
  "device_id": "jf-device-e2e",
  "device_name": "jellykodi-e2e",
  "socket_path": "/root/.kodi/userdata/addon_data/plugin.video.jellykodi/jellykodi.sock",
  "kodi_db_dir": "/root/.kodi/userdata/Database",
  "staging_dir": "/root/.kodi/temp",
  "map_db_path": "/root/.kodi/userdata/addon_data/plugin.video.jellykodi/jellykodi_map.db",
  "playback_timeout_secs": 20,
  "http_timeout_secs": 120,
  "sync_page_size": 25,
  "sync_concurrency": 4,
  "sync_concurrency_playing": 1,
  "cast_limit": 15,
  "kodisync_poll_secs": 30,
  "widget_now_timeout_secs": 20,
  "widget_prime_timeout_secs": 60,
  "ws_reconnect_initial_ms": 200,
  "ws_reconnect_max_ms": 2000,
  "kodisync_publish_delay_secs": 0
}
EOF

# ---- run Kodi headless in the container ----------------------------------
# kodi runs with the ALSA audio backend (pipewire's thread-loop asserts and
# aborts without a pipewire daemon) against the /etc/asound.conf null device,
# with stdout/stderr captured in-container; the container stays up after a
# kodi exit (`sleep infinity`) so failure diagnostics can exec in.
log "starting container $CONTAINER (xvfb-run kodi, --network host, port $KODI_PORT)"
docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
docker run -d \
  --name "$CONTAINER" \
  --network host \
  --shm-size 512m \
  -v "$WORK/config.json:/root/.kodi/userdata/addon_data/plugin.video.jellykodi/config.json:ro" \
  -v "$WORK/guisettings.xml:/root/.kodi/userdata/guisettings.xml" \
  "$IMAGE" \
  bash -c 'xvfb-run -a -s "-screen 0 1280x720x24" kodi --audio-backend=alsa \
    > /root/kodi-stdout.log 2>&1; echo "kodi exited rc=$?" >> /root/kodi-stdout.log; \
    exec sleep infinity'

# ---- bounded wait for JSONRPC.Version -----------------------------------
log "waiting for Kodi JSON-RPC at $KODI_URL/jsonrpc (timeout ${BOOT_TIMEOUT}s)"
if ! python3 - "$KODI_URL/jsonrpc" "$BOOT_TIMEOUT" "$CONTAINER" <<'PY'
import json
import subprocess
import sys
import time
import urllib.request

url, timeout, container = sys.argv[1], float(sys.argv[2]), sys.argv[3]
payload = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "JSONRPC.Version"}).encode()
deadline = time.monotonic() + timeout
last = "no attempt made"


def kodi_exited() -> bool:
    probe = subprocess.run(
        ["docker", "exec", container, "grep", "-m1", "kodi exited", "/root/kodi-stdout.log"],
        capture_output=True,
    )
    return probe.returncode == 0


while time.monotonic() < deadline:
    if kodi_exited():
        print("kodi process exited before serving JSON-RPC")
        sys.exit(1)
    try:
        req = urllib.request.Request(
            url, data=payload, headers={"Content-Type": "application/json"}
        )
        with urllib.request.urlopen(req, timeout=5) as resp:
            body = json.loads(resp.read().decode())
        if "result" in body:
            print("JSONRPC.Version ->", json.dumps(body["result"]))
            sys.exit(0)
        last = repr(body)
    except Exception as exc:  # noqa: BLE001 - report and retry until the deadline
        last = repr(exc)
    time.sleep(1)
print(f"JSONRPC.Version did not answer within {timeout:.0f}s; last: {last}")
sys.exit(1)
PY
then
  dump_kodi_state
  die "Kodi never came up — see the tails above"
fi

# ---- drive real Kodi -----------------------------------------------------
log "running drive.py against real Kodi"
set +e
KODI_URL="$KODI_URL" FAKE_URL="$FAKE_URL" SYNC_GATE="$GATE" \
  python3 "$REPO_ROOT/e2e/kodi_container/drive.py"
rc=$?
set -e
if [ "$rc" -ne 0 ]; then
  dump_kodi_state
  die "drive.py failed (exit $rc)"
fi

log "real-Kodi container tier passed"
