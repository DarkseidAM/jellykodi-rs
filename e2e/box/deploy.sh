#!/usr/bin/env bash
# Live CoreELEC box tier — backup-then-deploy of plugin.video.jellykodi.
#
# Runs from the CI runner (or a dev machine) against the user's live media box
# over SSH. Sequence (all remote work is non-interactive):
#   1. Record the pre-deploy movie count over JSON-RPC (Kodi must be running).
#   2. Claim a fresh backup group directory
#      /storage/backup/jellykodi-e2e-<deploy-id>/ (refusing an id that already
#      has one), record the invocation token in `deploying`, then stop Kodi and
#      `killall -9 jellykodi-rs` and take a QUIESCENT snapshot: addon.tar,
#      MyVideos150.db (+ -wal), jellykodi_map.db (+ sidecars) and baseline.
#      `complete` is written last; rollback requires it.
#   3. scp the new binary + the four .py files + addon.xml.
#   4. chmod +x the binary and `systemctl start kodi`.
#
# Failure safety: the EXIT trap is armed before the remote backup call and
# invokes rollback.sh with the SAME deploy id/token. CI does the same on job
# failure, so scp/start failures (and a lost SSH response after the box was
# mutated) can never leave the box half-deployed. Rollback restores only the
# group for this invocation; a reused id or a preflight failure is a no-op.
#
# Inputs (env; never hardcode box addresses in this public repo):
#   BOX_SSH_HOST        Tailscale address of the CoreELEC box (REQUIRED)
#   BOX_SSH_USER        SSH user (default: root)
#   E2E_DEPLOY_ID       unique id for this deployment's backup group
#                       (default: UTC timestamp; CI passes the run id)
#   E2E_DEPLOY_TOKEN    per-invocation token written into `deploying`
#                       (default: a fresh timestamp+pid; rollback compares it)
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

DEPLOY_ID=${E2E_DEPLOY_ID:-$(date -u +%Y%m%d%H%M%S)}
case "$DEPLOY_ID" in
  *[!A-Za-z0-9._-]*) die "E2E_DEPLOY_ID may only contain [A-Za-z0-9._-]: '$DEPLOY_ID'" ;;
esac
# Fresh per invocation, even when an id is supplied: a group left by an older
# run can never match this token, so rollback won't restore it.
DEPLOY_TOKEN=${E2E_DEPLOY_TOKEN:-$(date -u +%Y%m%d%H%M%S)-$$}
case "$DEPLOY_TOKEN" in
  *[!A-Za-z0-9._-]*) die "E2E_DEPLOY_TOKEN may only contain [A-Za-z0-9._-]: '$DEPLOY_TOKEN'" ;;
esac

# ---- fixed on-box layout (see the project ops docs) ---------------------
ADDON_DIR=/storage/.kodi/addons/plugin.video.jellykodi
ADDON_DATA_DIR=/storage/.kodi/userdata/addon_data/plugin.video.jellykodi
MAP_DB=$ADDON_DATA_DIR/jellykodi_map.db
DB_DIR=/storage/.kodi/userdata/Database
BACKUP_DIR=/storage/backup
BACKUP_GROUP=jellykodi-e2e-$DEPLOY_ID

SSH_OPTS=(-o BatchMode=yes -o ConnectTimeout=5 -o ServerAliveInterval=5 -o ServerAliveCountMax=3)
ssh_box() { ssh "${SSH_OPTS[@]}" "$BOX_SSH_USER@$BOX_SSH_HOST" "$@"; }
scp_box() { scp "${SSH_OPTS[@]}" "$@"; }

# ---- box-wide lock ------------------------------------------------------
# The CI concurrency group covers CI runs only; this lock also excludes local
# runs (and a manual rollback) from interleaving writers on one box.
#
# The lock and the rollback claim are FILES created atomically with `ln`, so
# each always has complete owner content. There is no ownerless window to
# reclaim and age is never used to break a lock or a claim.
BOX_LOCK=$BACKUP_DIR/.jellykodi-e2e.lock
BOX_CLAIM=$BACKUP_DIR/.jellykodi-e2e.rollback-claim
BOX_MUTEX=$BACKUP_DIR/.jellykodi-e2e.mutex
LOCK_OWNER="$DEPLOY_ID:$DEPLOY_TOKEN"
BOX_LOCK_OWNED=0

acquire_box_lock() {
  local got
  ssh_box "mkdir -p '$BACKUP_DIR'" || die "could not create $BACKUP_DIR on the box"
  ssh_box "command -v flock >/dev/null 2>&1" || die "flock is required on the box for the box-wide lock"
  got=$(ssh_box "
    # All lock/claim reads and writes are serialized by a kernel flock; the
    # lock is released automatically when this shell exits, even on a crash.
    exec 9>>'$BOX_MUTEX'
    i=0
    while ! flock -n 9; do
      i=\$((i+1))
      if [ \"\$i\" -ge 5 ]; then echo lock-timeout; exit 0; fi
      sleep 1
    done
    if [ -d '$BOX_LOCK' ]; then echo legacy-lock; exit 0; fi
    if [ -f '$BOX_LOCK' ]; then echo \"held: \$(cat '$BOX_LOCK' 2>/dev/null || true)\"; exit 0; fi
    tmp=\$(mktemp '$BACKUP_DIR/.jellykodi-e2e.lock.XXXXXX') || { echo temp-failed; exit 0; }
    printf '%s\n' '$LOCK_OWNER' > \"\$tmp\" || { rm -f \"\$tmp\"; echo temp-failed; exit 0; }
    if ln \"\$tmp\" '$BOX_LOCK' 2>/dev/null; then
      rm -f \"\$tmp\"
      echo acquired
    else
      rm -f \"\$tmp\"
      echo create-failed
    fi
  ") || die "could not acquire the box-wide deploy lock"
  case "$got" in
    acquired)
      BOX_LOCK_OWNED=1
      log "box lock acquired ($BOX_LOCK)"
      ;;
    legacy-lock)
      die "a legacy lock directory exists at $BOX_LOCK — remove it after confirming no box operation is active"
      ;;
    temp-failed|create-failed)
      die "could not create the box lock"
      ;;
    lock-timeout)
      die "another box operation is updating the lock — retry shortly"
      ;;
    *)
      die "another deployment holds the box lock ($got) — retry later, or remove $BOX_LOCK if it is stale"
      ;;
  esac
}

release_box_lock() {
  [ "$BOX_LOCK_OWNED" = "1" ] || return 0
  local state
  # Claim check and lock removal happen under the same flock as claim
  # creation, so no rollback can claim between them.
  state=$(ssh_box "
    exec 9>>'$BOX_MUTEX'
    i=0
    while ! flock -n 9; do
      i=\$((i+1))
      if [ \"\$i\" -ge 5 ]; then echo lock-timeout; exit 0; fi
      sleep 1
    done
    if [ -f '$BOX_CLAIM' ]; then
      echo claim
    elif [ -f '$BOX_LOCK' ] && [ \"\$(cat '$BOX_LOCK' 2>/dev/null)\" = '$LOCK_OWNER' ]; then
      if rm -f '$BOX_LOCK'; then echo removed; else echo remove-failed; fi
    else
      echo absent
    fi
  ") || { log "warning: could not release the box lock (remove $BOX_LOCK manually)"; return 0; }
  BOX_LOCK_OWNED=0
  case "$state" in
    removed) log "box lock released" ;;
    absent) : ;;
    claim) log "leaving the box lock for an active rollback claim" ;;
    lock-timeout) log "warning: timed out releasing the box lock (retry, or remove $BOX_LOCK manually)" ;;
    remove-failed) log "warning: could not remove the box lock (remove $BOX_LOCK manually)" ;;
    *) log "warning: unexpected box lock state: $state" ;;
  esac
}

ROLLBACK_ON_FAILURE=0
LOCK_RETAINED=0
HOLD_LOCK_FOR_SMOKE=${E2E_HOLD_LOCK_FOR_SMOKE:-0}
cleanup_on_error() {
  local rc=$?
  trap - EXIT
  if [ "$rc" -ne 0 ] && [ "$ROLLBACK_ON_FAILURE" = "1" ]; then
    # Keep holding the lock while rollback takes it over via the same
    # id/token: no other deployment can slip into the failure→recovery gap.
    log "deployment failed after the box may have been mutated — attempting recovery for $DEPLOY_ID"
    E2E_DEPLOY_ID="$DEPLOY_ID" E2E_DEPLOY_TOKEN="$DEPLOY_TOKEN" \
      bash "$SCRIPT_DIR/rollback.sh" \
      || log "automatic rollback FAILED — the box needs manual attention"
    release_box_lock
  elif [ "$LOCK_RETAINED" != "1" ]; then
    release_box_lock
  fi
  exit "$rc"
}
trap cleanup_on_error EXIT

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
acquire_box_lock

# ---- step 1: pre-deploy movie count (JSON-RPC, from the runner) --------
log "recording pre-deploy VideoLibrary.GetMovies count from $KODI_RPC_URL/jsonrpc"
BASELINE_COUNT=$(KODI_RPC_USER="$KODI_RPC_USER" KODI_RPC_PASS="$KODI_RPC_PASS" \
  python3 - "$KODI_RPC_URL" <<'PY'
import base64, json, os, sys, urllib.request

class _NoRedirect(urllib.request.HTTPRedirectHandler):
    # Kodi never needs a redirect; following one could leak the Basic
    # credentials to another origin.
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None

url = sys.argv[1].rstrip("/")
user, pwd = os.environ["KODI_RPC_USER"], os.environ["KODI_RPC_PASS"]
payload = json.dumps({
    "jsonrpc": "2.0", "id": 1, "method": "VideoLibrary.GetMovies",
    "params": {"properties": ["title"]},
}).encode()
req = urllib.request.Request(url + "/jsonrpc", data=payload,
                             headers={"Content-Type": "application/json"})
req.add_header("Authorization", "Basic " + base64.b64encode(f"{user}:{pwd}".encode()).decode())
opener = urllib.request.build_opener(_NoRedirect)
try:
    with opener.open(req, timeout=30) as resp:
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

# ---- step 2: quiesce both writers, then take a consistent backup -------
# Everything is copied with Kodi stopped and the daemon dead, so the DB, its
# WAL and the daemon's mapping DB all describe the same instant. The group is
# assembled under a hidden partial directory and published by writing
# `complete` only after every copy succeeds; rollback requires it.
#
# The local trap is armed BEFORE this call: if SSH reports failure after the
# remote side stopped Kodi, the recovery path can still run.
ROLLBACK_ON_FAILURE=1
log "stopping kodi + jellykodi-rs and taking a quiescent backup group $BACKUP_GROUP"
ssh_box "E2E_DEPLOY_ID='$DEPLOY_ID' E2E_DEPLOY_TOKEN='$DEPLOY_TOKEN' E2E_BASELINE='$BASELINE_COUNT' bash -s" <<REMOTE
set -euo pipefail
GROUP="$BACKUP_DIR/jellykodi-e2e-\$E2E_DEPLOY_ID"
BASE_COUNT="\$E2E_BASELINE"
TOKEN="\$E2E_DEPLOY_TOKEN"
ADDON_DIR=$ADDON_DIR
MAP_DB=$MAP_DB
DB_DIR=$DB_DIR
BACKUP_DIR=$BACKUP_DIR
PARTIAL="\$BACKUP_DIR/.jellykodi-e2e-\$E2E_DEPLOY_ID.partial"

[ -d "\$ADDON_DIR" ] || { echo "addon dir missing on box: \$ADDON_DIR" >&2; exit 1; }
[ -f "\$DB_DIR/MyVideos150.db" ] || { echo "Kodi DB missing on box: \$DB_DIR/MyVideos150.db" >&2; exit 1; }
mkdir -p "\$BACKUP_DIR"

# Reject a reused id (or a leftover partial) before touching any marker,
# artifact or writer. The token check in rollback also prevents an older
# group from matching this invocation.
if [ -e "\$GROUP" ] || [ -e "\$PARTIAL" ]; then
  echo "backup group already exists for deployment \$E2E_DEPLOY_ID — use a fresh id" >&2
  exit 1
fi
mkdir "\$GROUP"
printf '%s\n' "\$TOKEN" > "\$GROUP/deploying"
mkdir "\$PARTIAL"

MUTATION_STARTED=0
restart_on_error() {
  rc=\$?
  if [ "\$rc" -ne 0 ] && [ "\$MUTATION_STARTED" = "1" ]; then
    echo "backup failed after Kodi stopped — restarting it" >&2
    systemctl start kodi || true
  fi
  # The partial dir belongs to this invocation; drop it so a retry with the
  # same id is not blocked by the guard above.
  if [ "\$rc" -ne 0 ]; then rm -rf "\$PARTIAL"; fi
  exit "\$rc"
}
trap restart_on_error EXIT

# stop both writers; "already inactive" is fine, "still active" is not
MUTATION_STARTED=1
if systemctl is-active --quiet kodi; then
  systemctl stop kodi
fi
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

# quiescent copies into the empty partial directory
tar -cf "\$PARTIAL/addon.tar" -C /storage/.kodi/addons plugin.video.jellykodi
cp "\$DB_DIR/MyVideos150.db" "\$PARTIAL/MyVideos150.db"
if [ -f "\$DB_DIR/MyVideos150.db-wal" ]; then
  cp "\$DB_DIR/MyVideos150.db-wal" "\$PARTIAL/MyVideos150.db-wal"
fi
if [ -f "\$MAP_DB" ]; then
  cp "\$MAP_DB" "\$PARTIAL/jellykodi_map.db"
  if [ -f "\$MAP_DB-wal" ]; then cp "\$MAP_DB-wal" "\$PARTIAL/jellykodi_map.db-wal"; fi
  if [ -f "\$MAP_DB-shm" ]; then cp "\$MAP_DB-shm" "\$PARTIAL/jellykodi_map.db-shm"; fi
fi
printf '%s\n' "\$BASE_COUNT" > "\$PARTIAL/baseline"

# publish: artifacts first, `complete` LAST
mv "\$PARTIAL/addon.tar" "\$GROUP/addon.tar"
mv "\$PARTIAL/MyVideos150.db" "\$GROUP/MyVideos150.db"
if [ -f "\$PARTIAL/MyVideos150.db-wal" ]; then
  mv "\$PARTIAL/MyVideos150.db-wal" "\$GROUP/MyVideos150.db-wal"
fi
if [ -f "\$PARTIAL/jellykodi_map.db" ]; then
  mv "\$PARTIAL/jellykodi_map.db" "\$GROUP/jellykodi_map.db"
  if [ -f "\$PARTIAL/jellykodi_map.db-wal" ]; then
    mv "\$PARTIAL/jellykodi_map.db-wal" "\$GROUP/jellykodi_map.db-wal"
  fi
  if [ -f "\$PARTIAL/jellykodi_map.db-shm" ]; then
    mv "\$PARTIAL/jellykodi_map.db-shm" "\$GROUP/jellykodi_map.db-shm"
  fi
fi
mv "\$PARTIAL/baseline" "\$GROUP/baseline"
rm -rf "\$PARTIAL"
printf 'complete\n' > "\$GROUP/complete"
echo "backup published:"
ls -l "\$GROUP" || true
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

if [ "$HOLD_LOCK_FOR_SMOKE" = "1" ]; then
  # Record that this deployment still needs its smoke qualification. A passing
  # smoke (or a rollback) clears it; if the run is cancelled in between, the
  # retained lock plus this marker tell the next operator exactly what to
  # reconcile before clearing the lock.
  ssh_box "printf '%s\n' '$LOCK_OWNER' > '$BACKUP_DIR/$BACKUP_GROUP/qualification-pending'" \
    || die "could not record the pending qualification marker"
  # Keep the box locked from deploy through smoke: a second run cannot deploy
  # while this run's smoke is active. Smoke releases it on success; rollback
  # takes over the same-owner lock if smoke fails.
  LOCK_RETAINED=1
  log "box lock retained for smoke (smoke releases it on success; rollback takes it over on failure)"
fi
ROLLBACK_ON_FAILURE=0
if [ "$HOLD_LOCK_FOR_SMOKE" != "1" ]; then
  release_box_lock
fi
log "deployed $BINARY to $BOX_SSH_USER@$BOX_SSH_HOST:$ADDON_DIR (backup id: $DEPLOY_ID, baseline: $BASELINE_COUNT movies)"
log "rollback for this deployment: E2E_DEPLOY_ID=$DEPLOY_ID E2E_DEPLOY_TOKEN=\"\$(ssh $BOX_SSH_USER@$BOX_SSH_HOST cat '$BACKUP_DIR/$BACKUP_GROUP/deploying')\" bash e2e/box/rollback.sh"
