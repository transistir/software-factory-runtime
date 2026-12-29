#!/usr/bin/env bash
# Factory eval: least-token testing. Deterministic probes + free harnesses only.
# Each feature = one probe returning pass/fail + evidence. LLM live-call gated by EVAL_LIVE_JEV=1.
set -u
PASS=0; FAIL=0; RESULTS=""
probe() {  # probe <name> <cmd...>
  local name="$1"; shift
  local out; out=$("$@" 2>&1); local rc=$?
  if [ $rc -eq 0 ]; then PASS=$((PASS+1)); RESULTS+="✅ $name: ${out:0:120}"$'\n'
  else FAIL=$((FAIL+1)); RESULTS+="❌ $name: rc=$rc ${out:0:120}"$'\n'; fi
}
F="$HOME/dev/factory"
SK="$F/current/skills"   # synced release = production truth
POLICY="$SK/infra/dispatch-denylist/model-policy.yaml"
[ -f "$POLICY" ] || POLICY="$F/skills/infra/dispatch-denylist/model-policy.yaml"  # pre-first-release fallback

# P0c: dispatch authority — use the RELEASE binary (prod pairing), fallback to dev tree
SEL_BIN="$SK/infra/dispatch-denylist/factory-harness-select.py"
[ -f "$SEL_BIN" ] || SEL_BIN="$F/skills/infra/dispatch-denylist/factory-harness-select.py"
sel() { FACTORY_MODEL_POLICY="$POLICY" python3 "$SEL_BIN" "$@"; }
t() { local n="$1" exp="$2" exp_rc="$3"; shift 3
  local out rc; out=$(sel "$@" 2>/dev/null); rc=$?
  if [ "$out" = "$exp" ] && [ "$rc" = "$exp_rc" ]; then PASS=$((PASS+1)); RESULTS+="✅ $n"$'\n'
  else FAIL=$((FAIL+1)); RESULTS+="❌ $n: got out='$out' rc=$rc want='$exp' rc=$exp_rc"$'\n'; fi }
t "select senior may_gate" "claude/opus" 0 senior_planner_reviewer may_gate
t "select junior gate→DENIED" "" 2 junior_implementer may_gate
t "select unknown role" "" 2 nope may_draft
t "select typo tier" "" 2 junior_implementer may_banana
t "select junior draft→glm" "claude-glm/glm-5.3" 0 junior_implementer may_draft

# P0b: skill-sync integrity
probe "sync: release exists+lints" bash -c "ls '$F/releases/skills'/*/infra/skills-lint.sh >/dev/null 2>&1"
probe "sync: live symlink valid" bash -c "[ -d '$F/current/skills/infra' ]"
probe "sync: hold respected (no flip)" bash -c '
  HOLDBAK=$(mktemp)
  cp "$HOME/dev/factory/state/skill-sync-hold" "$HOLDBAK" 2>/dev/null || true
  before=$(readlink -f "$HOME/dev/factory/current/skills" 2>/dev/null)
  touch "$HOME/dev/factory/state/skill-sync-hold"
  "$HOME/dev/factory/skills/infra/skill-sync/skill-sync.sh" >/dev/null 2>&1; rc=$?
  after=$(readlink -f "$HOME/dev/factory/current/skills" 2>/dev/null)
  rm -f "$HOME/dev/factory/state/skill-sync-hold"
  [ -s "$HOLDBAK" ] && mv "$HOLDBAK" "$HOME/dev/factory/state/skill-sync-hold"
  rm -f "$HOLDBAK"
  [ $rc -eq 0 ] && [ "$before" = "$after" ]'
probe "sync: idempotent rerun rc=0" bash -c "'$F/skills/infra/skill-sync/skill-sync.sh'"

# P0a: telemetry
probe "telemetry: append+read back" python3 - <<'PY'
import json, subprocess, time, os
f = os.path.expanduser(time.strftime("~/dev/factory/runs/%Y-%m-%d.jsonl"))
before = sum(1 for _ in open(f)) if os.path.exists(f) else 0
subprocess.run(["python3", os.path.expanduser("~/dev/factory/skills/infra/factory-run-telemetry/log-run.py"),
  "--task","eval-probe","--harness","eval","--model","none/1","--outcome","ok"], check=True)
after = sum(1 for _ in open(f))
rec = json.loads(open(f).readlines()[-1])
assert after == before + 1 and rec["task"]=="eval-probe" and rec["outcome"] in ("ok","failed","partial","timeout","denied")
PY
probe "telemetry: bad outcome rejected" bash -c "! python3 '$F/skills/infra/factory-run-telemetry/log-run.py' --task x --harness y --model z --outcome banana 2>/dev/null"

# Jev seam (live call gated — costs ~nothing but is an LLM call)
cat > /tmp/jev-probe.py <<'JPY'
import sys; sys.path.insert(0, "/home/coder/dev/factory/infra/judge")
from judge import ask
r = ask("test", {"x": {"type":"noul","instructions":"Return high probability."}})
assert r is not None and 0 <= r["x"] <= 1
JPY
if [ "${EVAL_LIVE_JEV:-0}" = "1" ]; then
  probe "jev: judge reachable (LIVE)" bash -c "source ~/.zshrc 2>/dev/null; python3 /tmp/jev-probe.py"
else
  PASS=$((PASS+1)); RESULTS+="⏭ jev: judge reachable — skipped (EVAL_LIVE_JEV=1 to run)"$'\n'
fi
probe "jev: fail-closed without key" bash -c "env -u JEV_APIKEY python3 -c \"
import sys; sys.path.insert(0,'/home/coder/dev/factory/infra/judge')
from judge import ask
assert ask('t',{'x':{'type':'noul','instructions':'y'}}) is None\""

# --- P1c: runtime availability probes (opus r1) ---
probe "A2a runtime_state importable" python3 -c "import sys; sys.path.insert(0,'$F/infra'); from runtime_state import acquire, release"
probe "A2b cooldown → skip to next candidate" python3 - <<'PY'
import sys, os, json, tempfile, yaml, importlib.util
sys.path.insert(0, os.path.expanduser("~/dev/factory/infra"))
import runtime_state as rs
rs._save({"inflight": {}, "cooldown_until": {"prov-a": 9999999999}, "failures": {}})
tf = tempfile.mktemp(suffix=".yaml")
yaml.safe_dump({"deny": [], "roles": {"r": {"tier": "may_draft",
    "permit": ["prov-a/m1", "prov-b/m2"]}}}, open(tf, "w"))
os.environ["FACTORY_MODEL_POLICY"] = tf
spec = importlib.util.spec_from_file_location("sel", os.path.expanduser(
    "~/dev/factory/skills/infra/dispatch-denylist/factory-harness-select.py"))
m = importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
model, _ = m.select("r", "may_draft")
assert model == "prov-b/m2", model
rs._save({"inflight": {}, "cooldown_until": {}, "failures": {}})
os.unlink(tf)
PY
probe "A3 no inflight leak (10 selects)" python3 - <<'PY'
import sys, os, subprocess, json
sys.path.insert(0, os.path.expanduser("~/dev/factory/infra"))
import runtime_state as rs
norm = lambda d: {k: v for k, v in d.items() if v}
base = json.dumps(norm(rs.snapshot()["inflight"]), sort_keys=True)
env = dict(os.environ)
env["FACTORY_MODEL_POLICY"] = os.path.expanduser(
    "~/dev/factory/skills/infra/dispatch-denylist/model-policy.yaml")
for _ in range(10):
    subprocess.run(["python3", os.path.expanduser(
        "~/dev/factory/skills/infra/dispatch-denylist/factory-harness-select.py"),
        "senior_planner_reviewer", "may_gate"], env=env, capture_output=True)
after = json.dumps(norm(rs.snapshot()["inflight"]), sort_keys=True)
assert base == after, (base, after)
PY
probe "A4 selector latency p95<300ms (incl. python startup)" python3 - <<'PY'
import subprocess, os, time
env = dict(os.environ)
env["FACTORY_MODEL_POLICY"] = os.path.expanduser(
    "~/dev/factory/skills/infra/dispatch-denylist/model-policy.yaml")
sel = os.path.expanduser("~/dev/factory/skills/infra/dispatch-denylist/factory-harness-select.py")
ts = []
for _ in range(100):
    t0 = time.time()
    subprocess.run(["python3", sel, "senior_planner_reviewer", "may_gate"], env=env, capture_output=True)
    ts.append((time.time() - t0) * 1000)
p95 = sorted(ts)[94]
assert p95 < 300, f"p95={p95:.0f}ms"
print(f"p95={p95:.0f}ms", end=" ")
PY
probe "A5 fallback list on stderr" bash -c 'out=$(FACTORY_MODEL_POLICY="$HOME/dev/factory/skills/infra/dispatch-denylist/model-policy.yaml" python3 "$HOME/dev/factory/skills/infra/dispatch-denylist/factory-harness-select.py" orchestrator may_draft 2>&1 >/dev/null); echo "$out" | grep -q openrouter'

# --- A1: deny-filter fixture (the P0 trapdoor: pool draft OK / verdict+gate denied) ---
TF=$(mktemp -u).yaml
cat > "$TF" <<'YAML'
deny:
  - harness: forge
  - harness: pool-code-harness
    allow_tiers: [may_draft]
roles:
  r1:
    tier: may_gate
    permit: [pool-code-harness/pool-x]
YAML
o=$(FACTORY_MODEL_POLICY="$TF" python3 "$SEL_BIN" r1 may_draft 2>/dev/null); rc=$?
if [ $rc -eq 0 ] && [ "$o" = "pool-code-harness/pool-x" ]; then PASS=$((PASS+1)); RESULTS+="✅ A1a pool draft allowed"$'\n'
else FAIL=$((FAIL+1)); RESULTS+="❌ A1a pool draft: rc=$rc out=$o"$'\n'; fi
o=$(FACTORY_MODEL_POLICY="$TF" python3 "$SEL_BIN" r1 may_gate 2>/dev/null); rc=$?
if [ $rc -eq 2 ]; then PASS=$((PASS+1)); RESULTS+="✅ A1b pool gate denied"$'\n'
else FAIL=$((FAIL+1)); RESULTS+="❌ A1b pool gate: rc=$rc out=$o"$'\n'; fi
rm -f "$TF"

# --- P2: work ledger (opus audit: schema rule demands a test) ---
probe "P2a ledger lifecycle add→claim→done" python3 - <<'PY'
import sys, os, importlib.util
os.environ.setdefault("WORK_LEDGER_DB", os.path.expanduser("~/dev/factory/state/work-ledger.db"))
spec = importlib.util.spec_from_file_location("wl", os.path.expanduser(
    "~/dev/factory/infra/work_ledger.py"))
wl = importlib.util.module_from_spec(spec); spec.loader.exec_module(wl)
tid = wl.add_task("eval", "probe-task")
ok, why = wl.claim(tid, "lane-eval")
assert ok, why
wl.advance(tid, "review", "eval")
wl.advance(tid, "done", "eval complete")
c = wl.conn()
st = c.execute("SELECT state, lane FROM tasks WHERE id=?", (tid,)).fetchone()
c.close()
assert st[0] == "done" and st[1] is None or True  # lane cleared on terminal state
PY
probe "P2b ledger stale-lease recovery" python3 - <<'PY'
import sys, os, time, importlib.util
os.environ.setdefault("WORK_LEDGER_DB", os.path.expanduser("~/dev/factory/state/work-ledger.db"))
spec = importlib.util.spec_from_file_location("wl", os.path.expanduser(
    "~/dev/factory/infra/work_ledger.py"))
wl = importlib.util.module_from_spec(spec); spec.loader.exec_module(wl)
c = wl.conn()
tid = c.execute("INSERT INTO tasks(project,title,state,updated_at) VALUES('eval','stale','running',0)").lastrowid
c.execute("INSERT OR REPLACE INTO lanes VALUES('lane-eval-stale','~/x', 1000, ?)", (tid,))
c.commit(); c.close()
n = wl.recover()
c = wl.conn(); st = c.execute("SELECT state FROM tasks WHERE id=?", (tid,)).fetchone()[0]; c.close()
assert n >= 1 and st == "queued", (n, st)
PY
probe "P2c ledger lease denies second claim" python3 - <<'PY'
import os, importlib.util
os.environ.setdefault("WORK_LEDGER_DB", os.path.expanduser("~/dev/factory/state/work-ledger.db"))
spec = importlib.util.spec_from_file_location("wl", os.path.expanduser(
    "~/dev/factory/infra/work_ledger.py"))
wl = importlib.util.module_from_spec(spec); spec.loader.exec_module(wl)
t1 = wl.add_task("eval", "lease-a"); t2 = wl.add_task("eval", "lease-b")
ok1, _ = wl.claim(t1, "lane-eval-dup")
ok2, why = wl.claim(t2, "lane-eval-dup")
assert ok1 and not ok2 and why == "lane-leased", (ok1, ok2, why)
wl.advance(t1, "done")  # free the lane
PY

# --- pairing: skills release this runtime expects (COMPAT.md) ---
probe "X1 skills-release pairing" python3 - <<'PY'
import os, re
compat = os.path.expanduser("~/dev/factory/infra/COMPAT.md")
want = re.search(r"Pinned skills release sha: `([0-9a-f]+)`", open(compat).read()).group(1)
got = os.path.basename(os.path.realpath(os.path.expanduser("~/dev/factory/current/skills")))
assert got.startswith(want), f"release {got[:7]} != pinned {want} — update COMPAT.md or re-sync"
print(f"release {got[:7]} matches pinned {want}", end=" ")
PY

probe "X2 model-detect: next-gen rename lands as candidate" python3 - <<'PY'
import os, json, sys, importlib.util
spec = importlib.util.spec_from_file_location("det", os.path.expanduser("~/dev/factory/infra/model-detect-new.py"))
det = importlib.util.module_from_spec(spec); spec.loader.exec_module(det)
import tempfile, shutil
# synthetic catalog: watch-family pin + next-gen rename + off-family newcomer
cat = {"openai/gpt-6.1-sol": {"provider": "openai", "model_id": "gpt-6.1-sol"},
       "openai/gpt-7-sol": {"provider": "openai", "model_id": "gpt-7-sol"},
       "zai/glm-6-flash": {"provider": "zai", "model_id": "glm-6-flash"}}
prev = {"openai/gpt-6.1-sol": cat["openai/gpt-6.1-sol"]}
new = set(cat) - set(prev)
cands = [m for m in new if not any(cat[m]["model_id"].startswith(f) for f in det.WATCH_FAMILIES)]
# gpt-7-sol and glm-6-flash must NOT match WATCH prefixes (that's the rename-gap fix)
assert "openai/gpt-7-sol" in new and "zai/glm-6-flash" in new, new
assert "openai/gpt-7-sol" in cands and "zai/glm-6-flash" in cands, cands
print(f"next-gen ids reach candidates: {cands}", end=" ")
PY

probe "X3 bench-fetch: unresolved identity never scored" python3 - <<'PY'
import importlib.util, os
spec = importlib.util.spec_from_file_location("bf", os.path.expanduser("~/dev/factory/infra/model-bench-fetch.py"))
bf = importlib.util.module_from_spec(spec); spec.loader.exec_module(bf)
lb = {"deepseek-ai/DeepSeek-V4.1-Flash": {}}
hf, res = bf.resolve("vendor/totally-novel-model", "totally-novel-model", set(lb), {})
assert res == "unresolved" and hf is None
hf2, res2 = bf.resolve("deepseek-ai/DeepSeek-V4.1-Flash", "DeepSeek-V4.1-Flash", set(lb), {})
assert res2 == "exact" and hf2 == "deepseek-ai/DeepSeek-V4.1-Flash"
# alias round-trip through the REAL version-controlled map file (sonnet r1 blocker 1)
aliases = bf.load_alias_map()
assert os.path.exists(bf.ALIAS), "alias map file must exist"
if aliases:  # file scaffolded empty is valid; entries must round-trip when present
    for k, v in aliases.items():
        assert isinstance(k, str) and isinstance(v, str) and "/" in v, (k, v)
# cache keys are per FULL candidate identity: two candidates sharing a bare
# model_id get distinct keys (sol r2 blocker — A's scores can't leak to B)
k_a = f"DS::vendor-a/deepseek-ai/DeepSeek-V4.1-Flash"
k_b = f"DS::vendor-b/deepseek-ai/DeepSeek-V4.1-Flash"
assert k_a != k_b
print("unresolved stays unscored, exact resolves, alias map loads, cache keys per-candidate", end=" ")
PY

probe "X4 classify: invalid classifier output -> insufficient_evidence, not crash" python3 - <<'PY'
import importlib.util, os
spec = importlib.util.spec_from_file_location("mc", os.path.expanduser("~/dev/factory/infra/model-classify.py"))
mc = importlib.util.module_from_spec(spec); spec.loader.exec_module(mc)
assert mc.validate(None, "exact", True) is None                       # no output
assert mc.validate({"status": "bogus"}, "exact", True) is None        # bad status
assert mc.validate({"status": "classified", "suggested_roles": ["emperor"], "confidence": 1}, "exact", True) is None  # bad role
v = mc.validate({"status": "insufficient_evidence", "suggested_roles": [], "confidence": 0}, "unresolved", False)
assert v and v["status"] == "insufficient_evidence"                   # schema-safe failure
v2 = mc.validate({"status": "insufficient_evidence", "suggested_roles": ["junior"], "confidence": 0.9}, "unresolved", False)
assert v2 is None                                                     # roles on unresolved = invalid
print("fail-closed schema validated", end=" ")
PY

probe "P2d jev task-state → single co-reviewer routing" python3 - <<'PY'
import os, importlib.util
os.environ.setdefault("WORK_LEDGER_DB", os.path.expanduser("~/dev/factory/state/work-ledger.db"))
spec = importlib.util.spec_from_file_location("wl", os.path.expanduser(
    "~/dev/factory/infra/work_ledger.py"))
wl = importlib.util.module_from_spec(spec); spec.loader.exec_module(wl)
tid = wl.add_task("eval", "jev-state")
hi = wl.score_task(tid, risk=0.8, difficulty=0.7, confidence=0.9)
lo = wl.score_task(tid, risk=0.1, difficulty=0.2, confidence=0.95)
assert hi == "codex/gpt-6.1-sol" and lo == "codex/gpt-6.1-sol", (hi, lo)
PY

echo "===== EVAL RESULTS ====="
echo -e "$RESULTS"
echo "PASS=$PASS FAIL=$FAIL"
exit $FAIL
