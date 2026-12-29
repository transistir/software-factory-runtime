#!/usr/bin/env python3
"""P1b: model-catalog discovery. Daily cron. Queries provider model lists (free
endpoints only — no generation), diffs vs current catalog, writes *.proposed.
NEVER touches routing: promotion = human PR against model-policy/harness-state."""
import os, json, datetime, urllib.request, yaml

CATALOG = os.path.expanduser("~/dev/factory/state/model-catalog.yaml")


def fetch_openrouter():
    """Free listing: /api/v1/models — no key needed. Filter to our fallback vendors."""
    try:
        with urllib.request.urlopen("https://openrouter.ai/api/v1/models", timeout=20) as r:
            models = json.load(r)["data"]
        out = {}
        for m in models:
            mid = m.get("id", "")
            if any(v in mid for v in ("minimax", "deepseek", "qwen")):
                pricing = m.get("pricing", {})
                out[mid] = {
                    "prompt_usd_per_mtok": float(pricing.get("prompt", -1) or -1) * 1e6,
                    "completion_usd_per_mtok": float(pricing.get("completion", -1) or -1) * 1e6,
                    "context": m.get("context_length"),
                }
        return out
    except Exception as e:
        return {"_error": str(e)}


def _env_key(name):
    """Read a secret from the Hermes profile .env when not already exported
    (cron doesn't source ~/.hermes/.env)."""
    key = os.environ.get(name)
    if key:
        return key
    for envfile in (os.path.expanduser("~/.hermes/profiles/factory/.env"),
                    os.path.expanduser("~/.hermes/.env")):
        try:
            with open(envfile) as f:
                for line in f:
                    if line.startswith(name + "="):
                        return line.split("=", 1)[1].strip()
        except OSError:
            continue
    return None


def fetch_nvidia():
    key = _env_key("NVIDIA_API_KEY")
    if not key:
        return {"_error": "no NVIDIA_API_KEY"}
    try:
        req = urllib.request.Request("https://integrate.api.nvidia.com/v1/models",
                                     headers={"Authorization": f"Bearer {key}"})
        with urllib.request.urlopen(req, timeout=20) as r:
            models = json.load(r).get("data", [])
        return {m["id"]: {"pricing": "see nvidia docs"} for m in models
                if any(v in m["id"] for v in ("minimax", "deepseek"))}
    except Exception as e:
        return {"_error": str(e)}


def main():
    catalog = {
        "version": 1,
        "discovered_at": datetime.datetime.now().isoformat(timespec="seconds"),
        "openrouter": fetch_openrouter(),
        "nvidia": fetch_nvidia(),
    }
    prev = {}
    if os.path.exists(CATALOG):
        try:
            prev = yaml.safe_load(open(CATALOG)) or {}
        except Exception:
            prev = {}
    os.makedirs(os.path.dirname(CATALOG), exist_ok=True)
    prop = CATALOG + ".proposed"
    yaml.safe_dump(catalog, open(prop, "w"), sort_keys=False)
    # diff summary
    prev_ids = set((prev.get("openrouter") or {}).keys())
    new_ids = set(catalog["openrouter"].keys()) - prev_ids - {"_error"}
    print(json.dumps({"proposed": prop, "new_models": sorted(new_ids)[:10],
                      "n_new": len(new_ids), "prev_had": len(prev_ids)}))


if __name__ == "__main__":
    main()
