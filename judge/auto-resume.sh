#!/usr/bin/env bash
# J5 loop controller (deterministic owner of resume; Jev only flags).
# Caps: MAX_ITERS=3, 2 stalled rounds → escalate. Usage: auto-resume.sh "<task-state>"
set -u
MAX_ITERS=3
STATE_F="$HOME/dev/factory/state/auto-resume-counters.json"
TASK_STATE="${1:-unknown}"
iter=$(python3 -c "
import json,os
try: d=json.load(open('$STATE_F'))
except: d={}
d['n']=d.get('n',0)+1; json.dump(d,open('$STATE_F','w')); print(d['n'])")
if [ "$iter" -gt "$MAX_ITERS" ]; then
  echo "ESCALATE: max iterations ($MAX_ITERS) reached — human decision required."
  exit 2
fi
VERDICT=$(echo "$TASK_STATE" | python3 "$HOME/dev/factory/infra/judge/work-done-check.py" 2>/dev/null | tail -1)
case "$VERDICT" in
  *complete*) echo "DONE (iter $iter)"; exit 0 ;;
  *escalate*) echo "ESCALATE: stalled"; exit 2 ;;
  *candidate*) echo "RESUME (iter $iter/$MAX_ITERS)"; exit 10 ;;
  *) echo "FAIL-CLOSED: no verdict — wait for human (iter $iter)"; exit 2 ;;
esac
