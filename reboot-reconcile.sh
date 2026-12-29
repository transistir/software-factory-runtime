#!/usr/bin/env bash
# P2: @reboot reconciler — trusts git/gh reality over state files.
set -u
F="$HOME/dev/factory"
echo "== reboot reconciliation $(date -Iseconds)"
# 1. live skills symlink valid?
if [ ! -d "$F/current/skills/infra" ]; then
  LATEST=$(ls -1dt "$F/releases/skills"/*/ 2>/dev/null | head -1)
  if [ -n "$LATEST" ]; then ln -sfn "${LATEST%/}" "$F/current/skills"; echo "FIXED: live symlink → $LATEST"; fi
fi
# 2. dirty checkouts inventoried (never auto-cleaned)
for d in "$F/skills" "$F/repos/skills"/*/; do
  [ -d "$d/.git" ] || continue
  n=$(git -C "$d" status --porcelain 2>/dev/null | wc -l)
  b=$(git -C "$d" branch --show-current 2>/dev/null)
  [ "$n" -gt 0 ] && echo "DIRTY (preserved): $d on $b — $n files"
done
# 3. stale sync lock from dead process?
LOCK="$F/state/skill-sync.lock"
if [ -f "$LOCK" ] && ! flock -n "$LOCK" true 2>/dev/null; then echo "sync lock held (or stale)"; fi
# 4. resume-able tasks?
[ -f "$F/state/auto-resume-counters.json" ] && echo "NOTE: interrupted auto-resume counters exist"
echo "== reconcile complete"
