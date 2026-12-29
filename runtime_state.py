#!/usr/bin/env python3
"""P1c: runtime dispatch state — in-flight count + cooldowns per provider.
Owned by the dispatcher; separate from quota-state.yaml (that stays byte-compatible).
Consume: factory-harness-select.py consults this before returning a permit."""
import os, json, time, fcntl

STATE = os.path.expanduser("~/dev/factory/state/runtime-state.json")


def _load():
    try:
        return json.load(open(STATE))
    except Exception:
        return {"inflight": {}, "cooldown_until": {}, "failures": {}}


def _save(s):
    os.makedirs(os.path.dirname(STATE), exist_ok=True)
    tmp = STATE + ".tmp"
    json.dump(s, open(tmp, "w"))
    os.replace(tmp, STATE)  # atomic


LOCK = STATE + ".lock"


def _locked():
    f = open(LOCK, "w")
    fcntl.flock(f, fcntl.LOCK_EX)
    return f


def acquire(provider, max_inflight=4):
    lf = _locked()
    try:
        s = _load()
        now = time.time()
        if s.get("cooldown_until", {}).get(provider, 0) > now:
            return False, "cooldown"
        if s.get("inflight", {}).get(provider, 0) >= max_inflight:
            return False, "inflight-cap"
        s.setdefault("inflight", {})[provider] = s["inflight"].get(provider, 0) + 1
        _save(s)
        return True, "ok"
    finally:
        lf.close()


def release(provider, failed=False, cooldown_s=900):
    lf = _locked()
    try:
        s = _load()
        s.setdefault("inflight", {})[provider] = max(0, s.get("inflight", {}).get(provider, 1) - 1)
        if failed:
            f = s.setdefault("failures", {})
            f[provider] = f.get(provider, 0) + 1
            if f[provider] >= 3:  # 3 consecutive-ish failures → cooldown
                s.setdefault("cooldown_until", {})[provider] = time.time() + cooldown_s
                f[provider] = 0
        _save(s)
    finally:
        lf.close()


def available(provider):
    """Check-only: True if provider not in cooldown/inflight-cap (no side effects)."""
    s = _load()
    now = time.time()
    if s.get("cooldown_until", {}).get(provider, 0) > now:
        return False
    return s.get("inflight", {}).get(provider, 0) < 4


def snapshot():
    return _load()


if __name__ == "__main__":
    import sys
    cmd = sys.argv[1] if len(sys.argv) > 1 else "snapshot"
    if cmd == "acquire":
        ok, why = acquire(sys.argv[2]); print(json.dumps({"ok": ok, "why": why})); sys.exit(0 if ok else 3)
    elif cmd == "release":
        release(sys.argv[2], failed="--failed" in sys.argv); print("released")
    else:
        print(json.dumps(snapshot(), indent=1))
