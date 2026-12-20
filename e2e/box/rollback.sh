#!/usr/bin/env bash
# Live CoreELEC box tier — deployment-scoped rollback of plugin.video.jellykodi.
#
# This is the CI `if: failure()` step after deploy.sh + smoke.py, and the local
# safety net in scripts/e2e.sh. It restores EXACTLY the backup group recorded
# for the given deploy id:
#
#   /storage/backup/jellykodi-e2e-<deploy-id>/
#     addon.tar  MyVideos150.db  [MyVideos150.db-wal]
#     [jellykodi_map.db  [-wal]  [-shm]]  baseline  deploying  [complete]
#
# A group is eligible only when it carries BOTH `complete` (deploy.sh publishes
# it after every backup step succeeded) and `deploying` (written before the box
# is mutated). A build failure, a preflight failure, or an unrelated run
# therefore never restores a historical backup. The `deploying` content is an
# invocation token: when the caller supplies E2E_DEPLOY_TOKEN, a group from a
# different invocation is ignored even if the id was reused.
#
# Safe-by-construction notes:
#   * The whole restore set (addon archive + DB files) is staged and verified
#     BEFORE Kodi is stopped; a staging/space/copy failure leaves the running
#     installation untouched.
#   * Kodi's stop is verified (an already-inactive unit is fine; a unit still
#     active after `systemctl stop` aborts before any live file changes).
#   * The addon dir is swapped in from the staged tree, and staged DB files are
#     installed with `mv` (rename), so a failed copy can never leave a
#     truncated live database.
#   * If a failure happens AFTER live files were changed, Kodi is deliberately
#     left stopped and `deploying` is retained: starting it on a mixed addon/DB
#     set is unsafe. Rerunning this script retries the restore (idempotent).
#   * A successful restore removes `deploying`; an incomplete backup (no
#     `complete`) only restarts Kodi and removes the unusable group.
#
# Inputs (env; never hardcode box addresses in this public repo):
#   BOX_SSH_HOST      Tailscale address of the CoreELEC box (REQUIRED)
#   BOX_SSH_USER      SSH user (default: root)
#   E2E_DEPLOY_ID     the deploy id whose backup group to restore (REQUIRED)
#   E2E_DEPLOY_TOKEN  per-invocation token; when set it must match `deploying`

set -euo pipefail

log() { printf '[rollback] %s\n' "$*"; }
die() { printf '[rollback] ERROR: %s\n' "$*" >&2; exit 1; }

BOX_SSH_HOST=${BOX_SSH_HOST:-}
[ -n "$BOX_SSH_HOST" ] || die "BOX_SSH_HOST is not set (Tailscale address of the CoreELEC box)"
BOX_SSH_USER=${BOX_SSH_USER:-root}

DEPLOY_ID=${E2E_DEPLOY_ID:-}
[ -n "$DEPLOY_ID" ] || die "E2E_DEPLOY_ID is required — automatic recovery must restore a specific deployment, not the newest historical backup"
case "$DEPLOY_ID" in
  *[!A-Za-z0-9._-]*) die "E2E_DEPLOY_ID may only contain [A-Za-z0-9._-]: '$DEPLOY_ID'" ;;
esac
DEPLOY_TOKEN=${E2E_DEPLOY_TOKEN:-}
case "$DEPLOY_TOKEN" in
  *[!A-Za-z0-9._-]*) die "E2E_DEPLOY_TOKEN may only contain [A-Za-z0-9._-]" ;;
esac

ADDON_DIR=/storage/.kodi/addons/plugin.video.jellykodi
ADDON_DATA_DIR=/storage/.kodi/userdata/addon_data/plugin.video.jellykodi
MAP_DB=$ADDON_DATA_DIR/jellykodi_map.db
DB_DIR=/storage/.kodi/userdata/Database
BACKUP_DIR=/storage/backup
BACKUP_GROUP=jellykodi-e2e-$DEPLOY_ID

SSH_OPTS=(-o BatchMode=yes -o ConnectTimeout=5 -o ServerAliveInterval=5 -o ServerAliveCountMax=3)
ssh_box() { ssh "${SSH_OPTS[@]}" "$BOX_SSH_USER@$BOX_SSH_HOST" "$@"; }

# ---- box-wide lock (shared with deploy.sh) ------------------------------
# The lock and the rollback claim are FILES created atomically with `ln`, so
# each always has complete owner content. Every lock/claim decision runs under
# one kernel flock, so claim creation and lock removal cannot interleave; the
# flock is released automatically if the shell dies. A claim is never deleted
# by anyone but its owner; a crashed claim requires manual removal.
BOX_LOCK=$BACKUP_DIR/.jellykodi-e2e.lock
BOX_CLAIM=$BACKUP_DIR/.jellykodi-e2e.rollback-claim
BOX_MUTEX=$BACKUP_DIR/.jellykodi-e2e.mutex
LOCK_OWNER="$DEPLOY_ID:$DEPLOY_TOKEN"
BOX_LOCK_OWNED=0
BOX_CLAIM_OWNED=0

acquire_box_lock() {
  local got
  # The lock lives under BACKUP_DIR; create the parent first so a missing
  # directory is not mistaken for a held lock (and a missing group still
  # reaches its successful no-op).
  ssh_box "mkdir -p '$BACKUP_DIR'" || die "could not create $BACKUP_DIR on the box"
  ssh_box "command -v flock >/dev/null 2>&1" || die "flock is required on the box for the box-wide lock"
  got=$(ssh_box "
    exec 9>>'$BOX_MUTEX'
    i=0
    while ! flock -n 9; do
      i=\$((i+1))
      if [ \"\$i\" -ge 5 ]; then echo lock-timeout; exit 0; fi
      sleep 1
    done
    if [ -d '$BOX_LOCK' ]; then echo legacy-lock; exit 0; fi
    if [ -d '$BOX_CLAIM' ]; then echo legacy-claim; exit 0; fi

    if [ -f '$BOX_LOCK' ]; then
      owner=\$(cat '$BOX_LOCK' 2>/dev/null || true)
      if [ \"\$owner\" = '$LOCK_OWNER' ]; then
        lock_state=takeover
      else
        echo \"held: \$owner\"
        exit 0
      fi
    else
      tmp=\$(mktemp '$BACKUP_DIR/.jellykodi-e2e.lock.XXXXXX') || { echo temp-failed; exit 0; }
      printf '%s\n' '$LOCK_OWNER' > \"\$tmp\" || { rm -f \"\$tmp\"; echo temp-failed; exit 0; }
      if ln \"\$tmp\" '$BOX_LOCK' 2>/dev/null; then
        lock_state=created
      else
        rm -f \"\$tmp\"
        echo create-failed
        exit 0
      fi
      rm -f \"\$tmp\"
    fi

    if [ -f '$BOX_CLAIM' ]; then
      # Another rollback owns the claim; leave the lock in place for it.
      echo claim-held
      exit 0
    fi

    ctmp=\$(mktemp '$BACKUP_DIR/.jellykodi-e2e.claim.XXXXXX') || {
      [ \"\$lock_state\" = created ] && rm -f '$BOX_LOCK'
      echo temp-failed; exit 0
    }
    printf '%s\n' '$LOCK_OWNER' > \"\$ctmp\" || {
      rm -f \"\$ctmp\"; [ \"\$lock_state\" = created ] && rm -f '$BOX_LOCK'
      echo temp-failed; exit 0
    }
    if ln \"\$ctmp\" '$BOX_CLAIM' 2>/dev/null; then
      rm -f \"\$ctmp\"
      if [ \"\$lock_state\" = created ]; then echo acquired; else echo acquired-existing; fi
    else
      rm -f \"\$ctmp\"
      if [ -f '$BOX_CLAIM' ]; then
        echo claim-held
      else
        [ \"\$lock_state\" = created ] && rm -f '$BOX_LOCK'
        echo claim-failed
      fi
    fi
  ") || die "could not acquire the box-wide rollback lock"
  case "$got" in
    acquired)
      BOX_LOCK_OWNED=1
      BOX_CLAIM_OWNED=1
      log "box lock acquired ($BOX_LOCK)"
      ;;
    acquired-existing)
      # deploy.sh retained the lock for smoke; this rollback owns the same
      # invocation, so it takes it over under an exclusive claim.
      BOX_LOCK_OWNED=1
      BOX_CLAIM_OWNED=1
      log "box lock taken over ($BOX_LOCK)"
      ;;
    claim-held)
      die "another rollback for $DEPLOY_ID holds the claim — wait for it, or remove $BOX_LOCK and $BOX_CLAIM if stale"
      ;;
    legacy-lock|legacy-claim)
      die "a legacy lock/claim directory exists under $BACKUP_DIR — remove it after confirming no box operation is active"
      ;;
    temp-failed|create-failed|claim-failed)
      die "could not record the rollback lock state — lock not acquired"
      ;;
    lock-timeout)
      die "another box operation is updating the lock — retry shortly"
      ;;
    *)
      die "another deployment/rollback holds the box lock ($got) — retry later, or remove $BOX_LOCK if it is stale"
      ;;
  esac
}

release_box_lock() {
  [ "$BOX_LOCK_OWNED" = "1" ] || return 0
  local state
  # Claim removal and lock removal happen under the same flock that guards
  # claim creation, so no rollback can claim between the two removals.
  state=$(ssh_box "
    exec 9>>'$BOX_MUTEX'
    i=0
    while ! flock -n 9; do
      i=\$((i+1))
      if [ \"\$i\" -ge 5 ]; then echo lock-timeout; exit 0; fi
      sleep 1
    done
    if [ '$BOX_CLAIM_OWNED' = 1 ]; then
      if ! rm -f '$BOX_CLAIM'; then echo claim-remove-failed; exit 0; fi
    fi
    if [ -f '$BOX_LOCK' ] && [ \"\$(cat '$BOX_LOCK' 2>/dev/null)\" = '$LOCK_OWNER' ]; then
      if rm -f '$BOX_LOCK'; then echo removed; else echo remove-failed; fi
    else
      echo absent
    fi
  ") || { log "warning: could not release the box lock (remove $BOX_LOCK manually)"; return 0; }
  case "$state" in
    removed)
      BOX_CLAIM_OWNED=0
      BOX_LOCK_OWNED=0
      log "box lock released"
      ;;
    absent)
      BOX_CLAIM_OWNED=0
      BOX_LOCK_OWNED=0
      ;;
    claim-remove-failed)
      # Keep the lock and both ownership flags: the orphan claim would
      # otherwise block every later rollback.
      log "warning: could not remove the rollback claim; the lock is retained (manual removal needed)"
      ;;
    lock-timeout)
      log "warning: timed out releasing the box lock (retry, or remove $BOX_LOCK manually)"
      ;;
    remove-failed)
      # The claim is gone; retain the lock flag so the failure is not hidden.
      BOX_CLAIM_OWNED=0
      log "warning: could not remove the box lock (remove $BOX_LOCK manually)"
      ;;
    *) log "warning: unexpected box lock state: $state" ;;
  esac
}

cleanup() {
  local rc=$?
  trap - EXIT
  release_box_lock
  exit "$rc"
}
trap cleanup EXIT

log "preflight: ssh key auth to $BOX_SSH_USER@$BOX_SSH_HOST"
ssh_box 'echo ok' >/dev/null || die "ssh preflight failed — check BOX_SSH_HOST and key auth"
acquire_box_lock

# ---- is this deployment's backup eligible? -----------------------------
# A transient SSH failure must NOT read as "nothing to restore": only an rc=0
# with an explicit state is accepted.
state=$(ssh_box "if [ -f '$BACKUP_DIR/$BACKUP_GROUP/complete' ] && [ -f '$BACKUP_DIR/$BACKUP_GROUP/deploying' ]; then
    echo ready
  elif [ -f '$BACKUP_DIR/$BACKUP_GROUP/deploying' ]; then
    echo incomplete
  else
    echo missing
  fi") || die "could not inspect the backup group for $DEPLOY_ID — the box may be half-deployed"

if [ "$state" = "missing" ]; then
  log "no backup group for deployment $DEPLOY_ID — nothing to restore"
  exit 0
fi

# `deploying` carries the token of the invocation that created the group. A
# reused id (or an inherited E2E_DEPLOY_ID) must never restore an older run.
marker_token=$(ssh_box "cat '$BACKUP_DIR/$BACKUP_GROUP/deploying'") \
  || die "could not read the deploy marker for $DEPLOY_ID — the box may be half-deployed"
if [ -n "$DEPLOY_TOKEN" ] && [ "$marker_token" != "$DEPLOY_TOKEN" ]; then
  log "backup group $BACKUP_GROUP belongs to a different invocation — nothing to restore"
  exit 0
fi

case "$state" in
  ready) ;;
  incomplete)
    # The mutation phase started but no complete group was published (the
    # backup failed or SSH died mid-copy): there is nothing to restore, but
    # Kodi may have been stopped — bring it back and drop the unusable group.
    log "backup for $DEPLOY_ID is incomplete — ensuring Kodi is running (no restore)"
    ssh_box "systemctl start kodi && rm -rf '$BACKUP_DIR/$BACKUP_GROUP'" \
      || die "could not restart Kodi for the incomplete deployment $DEPLOY_ID"
    exit 0
    ;;
  *)
    die "unexpected backup state for $DEPLOY_ID: '$state'"
    ;;
esac
log "restoring backup group: $BACKUP_GROUP"

# ---- restore ------------------------------------------------------------
if ! ssh_box "E2E_DEPLOY_ID='$DEPLOY_ID' bash -s" <<REMOTE
set -euo pipefail
GROUP="$BACKUP_DIR/jellykodi-e2e-\$E2E_DEPLOY_ID"
ADDON_DIR=$ADDON_DIR
MAP_DB=$MAP_DB
DB_DIR=$DB_DIR
BACKUP_DIR=$BACKUP_DIR
TAR="\$GROUP/addon.tar"

# Stage and verify EVERYTHING before touching the running install.
RESTORE_TMP=\$(mktemp -d "\$BACKUP_DIR/jellykodi-restore-XXXXXX")
FILES_CHANGED=0
WRITERS_STOPPED=0
finish() {
  rc=\$?
  rm -rf "\$RESTORE_TMP"
  if [ "\$rc" -ne 0 ]; then
    if [ "\$FILES_CHANGED" = "1" ]; then
      echo "restore FAILED after live files changed — Kodi remains stopped;" >&2
      echo "backup retained at \$GROUP; rerun rollback for this id to retry" >&2
    elif [ "\$WRITERS_STOPPED" = "1" ]; then
      echo "restore aborted before live files changed — restarting Kodi" >&2
      systemctl start kodi || true
    fi
  fi
  exit "\$rc"
}
trap finish EXIT

same_size() { [ "\$(wc -c < "\$1")" = "\$(wc -c < "\$2")" ]; }

[ -f "\$TAR" ] || { echo "backup archive missing: \$TAR" >&2; exit 1; }
[ -f "\$GROUP/MyVideos150.db" ] || { echo "backup database missing: \$GROUP/MyVideos150.db" >&2; exit 1; }
tar -xf "\$TAR" -C "\$RESTORE_TMP"
[ -d "\$RESTORE_TMP/plugin.video.jellykodi" ] || {
  echo "backup \$TAR does not contain plugin.video.jellykodi/" >&2
  exit 1
}
mkdir -p "\$RESTORE_TMP/db"
cp "\$GROUP/MyVideos150.db" "\$RESTORE_TMP/db/MyVideos150.db"
same_size "\$GROUP/MyVideos150.db" "\$RESTORE_TMP/db/MyVideos150.db" \
  || { echo "staged Kodi DB copy is incomplete" >&2; exit 1; }
if [ -f "\$GROUP/MyVideos150.db-wal" ]; then
  cp "\$GROUP/MyVideos150.db-wal" "\$RESTORE_TMP/db/MyVideos150.db-wal"
  same_size "\$GROUP/MyVideos150.db-wal" "\$RESTORE_TMP/db/MyVideos150.db-wal" \
    || { echo "staged Kodi WAL copy is incomplete" >&2; exit 1; }
fi
if [ -f "\$GROUP/jellykodi_map.db" ]; then
  cp "\$GROUP/jellykodi_map.db" "\$RESTORE_TMP/db/jellykodi_map.db"
  same_size "\$GROUP/jellykodi_map.db" "\$RESTORE_TMP/db/jellykodi_map.db" \
    || { echo "staged mapping DB copy is incomplete" >&2; exit 1; }
  if [ -f "\$GROUP/jellykodi_map.db-wal" ]; then
    cp "\$GROUP/jellykodi_map.db-wal" "\$RESTORE_TMP/db/jellykodi_map.db-wal"
    same_size "\$GROUP/jellykodi_map.db-wal" "\$RESTORE_TMP/db/jellykodi_map.db-wal" \
      || { echo "staged mapping WAL copy is incomplete" >&2; exit 1; }
  fi
fi
echo "restore set staged and validated"

# stop both writers; "already inactive" is fine, "still active" aborts
WRITERS_STOPPED=1
if systemctl is-active --quiet kodi; then
  systemctl stop kodi
fi
if systemctl is-active --quiet kodi; then
  echo "kodi still active after systemctl stop — refusing to restore" >&2
  exit 1
fi
killall -9 jellykodi-rs 2>/dev/null || true
sleep 1
if pgrep -f '[j]ellykodi-rs' >/dev/null 2>&1; then
  echo "jellykodi-rs survived killall -9" >&2
  exit 1
fi

# From here on a failure must NOT restart Kodi on a mixed/partial set.
FILES_CHANGED=1

# install the staged DB set (rename = never a truncated destination)
rm -f "\$DB_DIR/MyVideos150.db-wal" "\$DB_DIR/MyVideos150.db-shm"
mv "\$RESTORE_TMP/db/MyVideos150.db" "\$DB_DIR/MyVideos150.db"
if [ -f "\$RESTORE_TMP/db/MyVideos150.db-wal" ]; then
  mv "\$RESTORE_TMP/db/MyVideos150.db-wal" "\$DB_DIR/MyVideos150.db-wal"
  echo "MyVideos150.db + -wal restored"
else
  echo "MyVideos150.db restored (no -wal in backup)"
fi

# restore the daemon's mapping DB + delta checkpoint with it
rm -f "\$MAP_DB" "\$MAP_DB-wal" "\$MAP_DB-shm"
if [ -f "\$RESTORE_TMP/db/jellykodi_map.db" ]; then
  mv "\$RESTORE_TMP/db/jellykodi_map.db" "\$MAP_DB"
  if [ -f "\$RESTORE_TMP/db/jellykodi_map.db-wal" ]; then
    mv "\$RESTORE_TMP/db/jellykodi_map.db-wal" "\$MAP_DB-wal"
  fi
  echo "jellykodi_map.db restored"
else
  echo "no jellykodi_map.db in the backup — removed the trial run's mapping/checkpoint"
fi

# swap the addon in (staged tree, never a half-extracted addon dir)
rm -rf "\$ADDON_DIR"
mv "\$RESTORE_TMP/plugin.video.jellykodi" "\$ADDON_DIR"
echo "addon dir restored from \$TAR"

# bring Kodi back (bounded wait) only after the consistent set is in place
systemctl start kodi
i=0
while [ \$i -lt 30 ]; do
  if systemctl is-active --quiet kodi; then
    rm -f "\$GROUP/qualification-pending" "\$GROUP/deploying"
    echo "kodi is active"
    exit 0
  fi
  i=\$((i + 1))
  sleep 1
done
echo "kodi did not become active within 30s after restore" >&2
exit 1
REMOTE
then
  die "restore of $BACKUP_GROUP FAILED — the box may need manual attention (backup kept at $BACKUP_DIR/$BACKUP_GROUP)"
fi

log "rollback complete: $BACKUP_GROUP restored, kodi restarted"
