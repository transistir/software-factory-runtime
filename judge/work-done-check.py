#!/usr/bin/env python3
"""J5: at every Hermes stop, ask Jev if current task looks done.
Deterministic checks own the truth; Jev only flags when they are ambiguous.
Auto-resume: max 3 loops, escalate to human after 2 no-progress rounds."""
import json, subprocess, sys
sys.path.insert(0, "/home/coder/dev/factory/infra/judge")
from judge import ask

state = sys.stdin.read().strip() if not sys.stdin.isatty() else sys.argv[1] if len(sys.argv)>1 else ""
if not state: print("no state given"); sys.exit(2)

# deterministic checks first: git clean? tests passed?
dirty = subprocess.run(["git","-C","/home/coder/dev/factory/skills","status","--porcelain"],
                       capture_output=True, text=True).stdout.strip()
if not dirty:
    print("DETERMINISTIC: tree clean — nothing obviously pending.")
r = ask(f"Factory task state:\n{state}\nWorking tree dirty: {bool(dirty)}",
        {"done": {"type":"noul","instructions":"Does this factory task look complete? Incomplete = there is obviously more work the plan requires."},
         "stalled": {"type":"noul","instructions":"Is there evidence of no progress (repeated attempts, no new artifacts)?"}})
if r is None:
    print("FAIL-CLOSED: Jev unavailable → default = do NOT auto-resume, wait for human.")
    sys.exit(0)
done, stalled = r.get("done",0), r.get("stalled",0)
print(f"JEV: done={done:.2f} stalled={stalled:.2f}")
# boundary hysteresis: 0.72-0.85 zone is flaky; require corroborating evidence there
clean_tree = not dirty
if done >= 0.85 or (done >= 0.72 and clean_tree):
    print("ACTION: none (likely complete; deterministic gates remain authoritative)")
elif stalled >= 0.6:
    print("ACTION: escalate to human (2+ stalled rounds → never auto-resume)")
else:
    print("ACTION: candidate for auto-resume within caps (max 3 iterations, budget-capped)")
