#!/usr/bin/env bash
# Live CoreELEC box tier — backup-then-deploy of plugin.video.jellykodi.
#
# Runs from the CI runner (or a dev machine) against the user's live media box
# over SSH. Sequence (all remote work is non-interactive):
#   1. Backup: tar the addon dir to /storage/backup/jellykodi-e2e-<ts>.tar,
#      copy MyVideos150.db (+ -wal) alongside it, and record the pre-deploy
#      VideoLibrary.GetMovies count to jellykodi-e2e-<ts>.baseline.
#   2. Stop Kodi and `killall -9 jellykodi-rs` (required — the running binary
#      is held open and scp would fail with "Text file busy").
#   3. scp the new binary + the four .py files + addon.xml.
#   4. chmod +x the binary and `systemctl start kodi`.
#
# Any failure aborts (set -e) before or during the copy; the backup is always
# taken first, so e2e/box/rollback.sh can restore the box from it.
#
# Inputs (env; never hardcode box addresses in this public repo):
#   BOX_SSH_HOST        Tailscale address of the CoreELEC box (REQUIRED)
#   BOX_SSH_USER        SSH user (default: root)
#   BINARY              path to the built aarch64 binary
#                       (default: <repo>/target/release/jellykodi-rs; $1 also works)
#   ADDON_SRC           dir with the addon sources
#                       (default: <repo>/plugin.video.jellykodi)
#   KODI_RPC_USER / KODI_RPC_PASS
#                       Kodi webserver JSON-RPC credentials (REQUIRED — used to
#                       record the pre-deploy movie count baseline)
#   KODI_RPC_URL        override the JSON-RPC base URL
#                       (default: http://$BOX_SSH_HOST:${KODI_RPC_PORT:-8080})
#   E2E_SKIP_ARCH_CHECK=1  deploy a non-aarch64 binary (emergency only)

set -euo pipefail

log() { printf '[deploy] %s\n' "$*"; }
die() { printf '[deploy] ERROR: %s\n' "$*" >&2; exit 1; }

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd "$SCRIPT_DIR/../.." && pwd)

# ---- inputs -------------------------------------------------------------
BOX_SSH_HOST=${BOX_SSH_HOST:-}
[ -n "$BOX_SSH_HOST" ] || die "BOX_SSH_HOST is not set (Tailscale address of the CoreELEC box)"
BOX_SSH_USER=${BOX_SSH_USER:-root}

BINARY=${1:-${BINARY:-$REPO_ROOT/target/release/jellykodi-rs}}
ADDON_SRC=${ADDON_SRC:-$REPO_ROOT/plugin.video.jellykodi}
KODI_RPC_PORT=${KODI_RPC_PORT:-8080}
KODI_RPC_URL=${KODI_RPC_URL:-http://$BOX_SSH_HOST:$KODI_RPC_PORT}
KODI_RPC_USER=${KODI_RPC_USER:-}
KODI_RPC_PASS=${KODI_RPC_PASS:-}

# ---- fixed on-box layout (see the project ops docs) ---------------------
ADDON_DIR=/storage/.kodi/addons/plugin.video.jellykodi
DB_DIR=/storage/.kodi/userdata/Database
BACKUP_DIR=/storage/backup
BACKUP_TS=$(date -u +%Y%m%d%H%M%S)
BACKUP_BASE=jellykodi-e2e-$BACKUP_TS

SSH_OPTS=(-o BatchMode=yes -o ConnectTimeout=5 -o ServerAliveInterval=5 -o ServerAliveCountMax=3)
ssh_box() { ssh "${SSH_OPTS[@]}" "$BOX_SSH_USER@$BOX_SSH_HOST" "$@"; }
scp_box() { scp "${SSH_OPTS[@]}" "$@"; }

# ---- preflight ----------------------------------------------------------
command -v python3 >/dev/null 2>&1 || die "python3 is required on the runner (baseline + smoke use it)"

[ -f "$BINARY" ] || die "binary not found: $BINARY (build with: cargo build --release)"
for f in addon.xml service.py default.py context.py version_match.py; do
  [ -f "$ADDON_SRC/$f" ] || die "addon source missing: $ADDON_SRC/$f"
done

[ -n "$KODI_RPC_USER" ] || die "KODI_RPC_USER is not set (needed to record the movie-count baseline)"
[ -n "$KODI_RPC_PASS" ] || die "KODI_RPC_PASS is not set (needed to record the movie-count baseline)"

if [ "${E2E_SKIP_ARCH_CHECK:-0}" != "1" ]; then
  # e_machine 183 == EM_AARCH64. scp'ing a foreign-arch binary onto the live
  # box would break the addon until rollback — refuse early.
  arch_ok=$(python3 - "$BINARY" <<'PY'
import struct, sys
with open(sys.argv[1], "rb") as fh:
    hdr = fh.read(20)
ok = hdr[:4] == b"\x7fELF" and hdr[4] == 2 and struct.unpack("<H", hdr[18:20])[0] == 183
print("yes" if ok else "no")
PY
)
  [ "$arch_ok" = "yes" ] || die "$BINARY is not an ELF aarch64 binary (set E2E_SKIP_ARCH_CHECK=1 to override)"
fi

log "preflight: ssh key auth to $BOX_SSH_USER@$BOX_SSH_HOST"
ssh_box 'echo ok' >/dev/null || die "ssh preflight failed — check BOX_SSH_HOST and key auth"

# ---- step 1a: pre-deploy movie count (JSON-RPC, from the runner) --------
log "recording pre-deploy VideoLibrary.GetMovies count from $KODI_RPC_URL/jsonrpc"
BASELINE_COUNT=$(KODI_RPC_USER="$KODI_RPC_USER" KODI_RPC_PASS="$KODI_RPC_PASS" \
  python3 - "$KODI_RPC_URL" <<'PY'
import base64, json, os, sys, urllib.request

url = sys.argv[1].rstrip("/")
user, pwd = os.environ["KODI_RPC_USER"], os.environ["KODI_RPC_PASS"]
payload = json.dumps({
    "jsonrpc": "2.0", "id": 1, "method": "VideoLibrary.GetMovies",
    "params": {"properties": ["title"]},
}).encode()
req = urllib.request.Request(url + "/jsonrpc", data=payload,
                             headers={"Content-Type": "application/json"})
req.add_header("Authorization", "Basic " + base64.b64encode(f"{user}:{pwd}".encode()).decode())
try:
    with urllib.request.urlopen(req, timeout=30) as resp:
        body = json.loads(resp.read().decode())
except Exception as exc:
    print(f"baseline GetMovies failed: {exc}", file=sys.stderr)
    sys.exit(1)
if "error" in body:
    print(f"baseline GetMovies error: {body['error']}", file=sys.stderr)
    sys.exit(1)
res = body.get("result") or {}
count = (res.get("limits") or {}).get("total")
if count is None:
    count = len(res.get("movies") or [])
print(count)
PY
)
[[ "$BASELINE_COUNT" =~ ^[0-9]+$ ]] || die "unexpected baseline count: '$BASELINE_COUNT'"
log "pre-deploy movie count: $BASELINE_COUNT"

# ---- step 1b: backup addon dir + DB copies + baseline marker -----------
log "backing up to $BACKUP_DIR/$BACKUP_BASE.{tar,db,db-wal,baseline}"
ssh_box "E2E_TS='$BACKUP_TS' E2E_BASELINE='$BASELINE_COUNT' bash -s" <<REMOTE
set -euo pipefail
TS="\$E2E_TS"
BASE="\$E2E_BASELINE"
ADDON_DIR=$ADDON_DIR
DB_DIR=$DB_DIR
BACKUP_DIR=$BACKUP_DIR

[ -d "\$ADDON_DIR" ] || { echo "addon dir missing on box: \$ADDON_DIR" >&2; exit 1; }
[ -f "\$DB_DIR/MyVideos150.db" ] || { echo "Kodi DB missing on box: \$DB_DIR/MyVideos150.db" >&2; exit 1; }
mkdir -p "\$BACKUP_DIR"

tar -cf "\$BACKUP_DIR/jellykodi-e2e-\$TS.tar" -C /storage/.kodi/addons plugin.video.jellykodi
cp "\$DB_DIR/MyVideos150.db" "\$BACKUP_DIR/jellykodi-e2e-\$TS.db"
if [ -f "\$DB_DIR/MyVideos150.db-wal" ]; then
  cp "\$DB_DIR/MyVideos150.db-wal" "\$BACKUP_DIR/jellykodi-e2e-\$TS.db-wal"
fi
printf '%s\n' "\$BASE" > "\$BACKUP_DIR/jellykodi-e2e-\$TS.baseline"
echo "backup written:"
ls -l "\$BACKUP_DIR/jellykodi-e2e-\$TS"* || true
REMOTE

# ---- step 2: stop Kodi, kill the sidecar -------------------------------
# killall -9 is required: the running binary is held open by jellykodi-rs and
# scp would otherwise fail with "Text file busy". "no process" is fine.
log "stopping kodi and killing jellykodi-rs"
ssh_box 'bash -s' <<'REMOTE'
set -euo pipefail
systemctl stop kodi
if systemctl is-active --quiet kodi; then
  echo "kodi still active after systemctl stop" >&2
  exit 1
fi
killall -9 jellykodi-rs 2>/dev/null || echo "killall: no jellykodi-rs process running (ok)"
sleep 1
if pgrep -f '[j]ellykodi-rs' >/dev/null 2>&1; then
  echo "jellykodi-rs survived killall -9" >&2
  exit 1
fi
REMOTE

# ---- step 3: copy the new build ---------------------------------------
log "copying binary + addon files"
ssh_box "mkdir -p '$ADDON_DIR/bin'"
scp_box "$BINARY" "$BOX_SSH_USER@$BOX_SSH_HOST:$ADDON_DIR/bin/jellykodi-rs"
for f in addon.xml service.py default.py context.py version_match.py; do
  scp_box "$ADDON_SRC/$f" "$BOX_SSH_USER@$BOX_SSH_HOST:$ADDON_DIR/$f"
done

# ---- step 4: make it executable, start Kodi ---------------------------
log "chmod +x binary and starting kodi"
ssh_box "chmod 0755 '$ADDON_DIR/bin/jellykodi-rs' && systemctl start kodi"

# bounded wait for the kodi unit to report active
for _ in $(seq 1 30); do
  if ssh_box 'systemctl is-active --quiet kodi'; then
    log "kodi is active"
    break
  fi
  sleep 1
done
ssh_box 'systemctl is-active --quiet kodi' || die "kodi did not become active within 30s"

log "deployed $BINARY to $BOX_SSH_USER@$BOX_SSH_HOST:$ADDON_DIR (backup id: $BACKUP_BASE, baseline: $BASELINE_COUNT movies)"
