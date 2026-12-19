#!/usr/bin/env bash
# Real-Kodi container tier (Task 14).
#
# Builds the tier image, runs the fake Jellyfin AND Kodi as containers on a
# dedicated bridge network:
#   * the fake lives in its own container on that network (never on a host
#     interface), so only the Kodi container can reach it — not the LAN;
#   * only Kodi's webserver is published, on 127.0.0.1:${KODI_PORT}, so the
#     host driver can reach JSON-RPC while Kodi's listeners (HTTP JSON-RPC,
#     TCP JSON-RPC/event server) stay off every host interface.
#
# Teardown discipline: the containers this invocation created and the network
# are torn down on EVERY exit path (trap); a pre-existing container or network
# with the same name is a hard error, never deleted. Nothing outside the
# distinctly-named image/containers/network below is touched — the machine's
# production Docker stack is left alone.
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
NETWORK="${JELLYKODI_E2E_NETWORK:-jellykodi-e2e-net}"
FAKE_CONTAINER="${JELLYKODI_E2E_FAKE_CONTAINER:-jellykodi-e2e-fake}"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/jellykodi-e2e-kodi.XXXXXX")"
GATE="$WORK/sync.gate"
FAKE_ID=""
CONTAINER_ID=""
NETWORK_CREATED=0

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
  if [ -n "$CONTAINER_ID" ]; then
    log "teardown: removing container $CONTAINER_ID"
    docker rm -f "$CONTAINER_ID" >/dev/null 2>&1
  fi
  if [ -n "$FAKE_ID" ]; then
    log "teardown: removing fake Jellyfin container $FAKE_ID"
    docker rm -f "$FAKE_ID" >/dev/null 2>&1
  fi
  if [ "$NETWORK_CREATED" = "1" ]; then
    log "teardown: removing network $NETWORK"
    docker network rm "$NETWORK" >/dev/null 2>&1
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

# The webserver port is published on host loopback only. Fail early (with a
# hint) if it is already taken — this machine may run other services on 8080.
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

# Never adopt (or delete) another run's container/network: both names are
# fixed, so a collision means an earlier run is still alive.
for cname in "$CONTAINER" "$FAKE_CONTAINER"; do
  if docker ps -a --filter "name=^${cname}$" --format '{{.ID}}' | grep -q .; then
    die "container name $cname is already in use — remove it or override the tier's container name"
  fi
done
if docker network inspect "$NETWORK" >/dev/null 2>&1; then
  die "docker network $NETWORK already exists — remove it or set JELLYKODI_E2E_NETWORK"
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

# ---- dedicated bridge network (fake reachable only from it) --------------
log "creating network $NETWORK"
docker network create "$NETWORK" >/dev/null
NETWORK_CREATED=1

# ---- start the fake Jellyfin in its own container ------------------------
# Started AFTER the image build so the sync gate below (held until drive.py has
# observed the pre-swap empty library) can never expire during a slow first
# build. The fake runs on the tier network (never a host interface): the Kodi
# sidecar reaches it by container name, and fake_server.py patches the app
# BEFORE start_fake so its routes bind:
#   - video_stream serves a real playable video (pure-stdlib uncompressed AVI;
#     the stock fake serves 7 junk bytes, which real Kodi cannot play) so
#     Player.Open can report a playing video;
#   - the Items-family handlers hold until the sync gate file appears, so
#     drive.py deterministically observes the pre-swap empty library that real
#     Kodi already holds open, then releases the first full sync and watches
#     the staging swap land into that same open DB.
log "starting fake Jellyfin container $FAKE_CONTAINER on $NETWORK"
FAKE_ID=$(docker run -d \
  --name "$FAKE_CONTAINER" \
  --network "$NETWORK" \
  -v "$REPO_ROOT:/e2e-repo:ro" \
  -v "$WORK:/e2e-work" \
  "$IMAGE" \
  python3 /e2e-repo/e2e/kodi_container/fake_server.py \
    --repo-root /e2e-repo \
    --url-file /e2e-work/fake.url \
    --gate /e2e-work/sync.gate \
    --advertise-host "$FAKE_CONTAINER")

log "waiting for the fake to report its base URL"
for _ in $(seq 1 60); do
  [ -s "$WORK/fake.url" ] && break
  docker inspect -f '{{.State.Running}}' "$FAKE_ID" 2>/dev/null | grep -q true \
    || die "fake Jellyfin container died during startup"
  sleep 0.5
done
[ -s "$WORK/fake.url" ] || die "fake Jellyfin never reported a base URL"
FAKE_URL="$(head -n 1 "$WORK/fake.url" | tr -d '[:space:]')"
log "fake Jellyfin at $FAKE_URL (container $FAKE_CONTAINER)"

# ---- guisettings override (JSON-RPC port knob) + sidecar config.json ------
# Same content as the Dockerfile's baked guisettings.xml, with the JSON-RPC
# port substituted (default 8080; JELLYKODI_E2E_KODI_PORT for hosts whose
# 8080 is taken). Auth stays off because the container is reachable only via
# the dedicated bridge and the loopback-published webserver port.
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
log "starting container $CONTAINER (xvfb-run kodi, bridge $NETWORK, 127.0.0.1:$KODI_PORT published)"
CONTAINER_ID=$(docker run -d \
  --name "$CONTAINER" \
  --network "$NETWORK" \
  -p "127.0.0.1:${KODI_PORT}:${KODI_PORT}" \
  --shm-size 512m \
  -v "$WORK/config.json:/root/.kodi/userdata/addon_data/plugin.video.jellykodi/config.json:ro" \
  -v "$WORK/guisettings.xml:/root/.kodi/userdata/guisettings.xml" \
  "$IMAGE" \
  bash -c 'xvfb-run -a -s "-screen 0 1280x720x24" kodi --audio-backend=alsa \
    > /root/kodi-stdout.log 2>&1; echo "kodi exited rc=$?" >> /root/kodi-stdout.log; \
    exec sleep infinity')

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
