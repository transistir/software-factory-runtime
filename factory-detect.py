#!/usr/bin/env python3
"""P1a: detect machine providers -> machine-profile.yaml (env NAMES only, never values).
Probes: binary presence -> credential env. Proposes .proposed file; never overwrites silently."""
import os, shutil, yaml, json, sys, datetime

HOME_PROVIDERS = {
    "claude": ("claude", []),
    "codex": ("codex", []),
    "agy": ("agy", []),
    "kiro": ("kiro", []),
    "kilo": ("kilo", []),
    "qwen": ("qwen", ["QWEN_API_KEY"]),
    "zai-glm": (None, ["GLM_API_KEY", "ZAI_TOKEN"]),
    "opencode-go": ("opencode", []),
    "nvidia": (None, ["NVIDIA_API_KEY"]),
    "deepseek": (None, ["DEEPSEEK_API_KEY"]),
    "poolside": ("poolside", ["POOLSIDE_API_KEY"]),
}
OUT = os.path.expanduser("~/dev/factory/state/machine-profile.yaml")


def detect():
    prof = {
        "version": 1,
        "generated_at": datetime.datetime.now().isoformat(timespec="seconds"),
        "machine": os.uname().nodename,
        "providers": {},
    }
    for name, (binary, envs) in HOME_PROVIDERS.items():
        entry = {
            "binary": bool(binary) and shutil.which(binary) is not None,
            "credentials": [e for e in envs if os.environ.get(e)],
        }
        entry["status"] = "ready" if (entry["binary"] or entry["credentials"]) else "absent"
        prof["providers"][name] = entry
    return prof


if __name__ == "__main__":
    prof = detect()
    out = os.path.expanduser(OUT)
    os.makedirs(os.path.dirname(out), exist_ok=True)
    prop = out + ".proposed"
    yaml.safe_dump(prof, open(prop, "w"), sort_keys=False)
    prev = yaml.safe_load(open(out)) if os.path.exists(out) else {}
    changed = prev.get("providers") != prof["providers"] if prev else True
    print(json.dumps({"proposed": prop, "changed_vs_current": changed}))
