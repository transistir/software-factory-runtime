#!/usr/bin/env python3
"""factory judge seam — backend-agnostic calibrated yes/no + choice.
Deterministic callers own all decisions; this only ADVISES.
Env: JEV_APIKEY. Fails closed (returns None) — callers must have a default path."""
import json, os, sys, time, urllib.request

ENDPOINT = "https://api.typesafe.ai/v1/systemone"
CACHE_TTL = 300  # identical question+state within 5min reuses answer

def ask(state: str, questions: dict, default=None):
    """questions: {id: {"type":"noul"|"choice"|"score", ...}}. Returns {id: value} or default."""
    key = os.environ.get("JEV_APIKEY")
    if not key:
        return default
    cache = os.path.expanduser("~/.cache/factory-judge.json")
    try:
        mem = json.load(open(cache)) if os.path.exists(cache) else {}
        hit = mem.get(f"{hash((state, json.dumps(questions, sort_keys=True)))}")
        if hit and time.time() - hit["t"] < CACHE_TTL:
            return hit["a"]
    except Exception:
        mem = {}
    body = json.dumps({"state": state, "questions": questions, "model": "jev-latest"}).encode()
    req = urllib.request.Request(ENDPOINT, data=body,
        headers={"Authorization": f"Bearer {key}", "Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=20) as r:
            resp = json.load(r)
        out = {}
        for qid, ans in resp["answers"].items():
            out[qid] = ans.get("noul", ans.get("choice", ans.get("score")))
        mem[f"{hash((state, json.dumps(questions, sort_keys=True)))}"] = {"t": time.time(), "a": out}
        os.makedirs(os.path.dirname(cache), exist_ok=True)
        json.dump(mem, open(cache, "w"))
        return out
    except Exception as e:
        print(f"judge: fail-closed ({e})", file=sys.stderr)
        return default

if __name__ == "__main__":
    # CLI: echo state | judge.py '<json questions>'
    state = sys.stdin.read().strip()
    qs = json.loads(sys.argv[1])
    print(json.dumps(ask(state, qs)))
