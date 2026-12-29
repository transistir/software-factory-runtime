#!/usr/bin/env python3
"""Stage 1 of the model-fit pipeline (spec: docs/model-fit-pipeline-spec.md).

Diff today's models.dev catalog against the persisted snapshot. Every NEW
(provider, model_id) identity is appended to state/model-events.jsonl (the
fix for the next-gen rename gap: gpt-7 never matches family prefix "gpt-6",
but it IS a new identity). Candidates outside WATCH families are written to
state/model-fit-candidates.json for the benchmark/classify stages.

Proposes only — never touches routing. Bootstrap: --bootstrap writes the
snapshot and exits without proposing (first run must not queue the catalog).
"""
import json, os, sys, urllib.request

URL = "https://models.dev/api.json"
FACTORY = os.path.expanduser("~/dev/factory")
SNAPSHOT = os.path.join(FACTORY, "state", "catalog-snapshot.json")
EVENTS = os.path.join(FACTORY, "state", "model-events.jsonl")
CANDIDATES = os.path.join(FACTORY, "state", "model-fit-candidates.json")

# WATCH families are handled by model-staleness-check.py; this pipeline only
# proposes classification for identities OUTSIDE watched families.
WATCH_FAMILIES = ("claude-opus", "gpt-6", "glm-5", "deepseek-v4")
SKIP = ("vision", "turbo", "image", "audio", "preview", "exp", "omni", "computer",
        "whisper", "embedding", "moderation", "tts", "image-gen")


def load_catalog():
    req = urllib.request.Request(URL, headers={"User-Agent": "factory-detect/1.0"})
    data = json.load(urllib.request.urlopen(req, timeout=30))
    catalog = {}
    for provider, pdata in data.items():
        for mid, m in (pdata.get("models") or {}).items():
            catalog[f"{provider}/{mid}"] = {
                "provider": provider, "model_id": mid,
                "name": m.get("name"), "release_date": m.get("release_date"),
                "cost": m.get("cost"), "limit": m.get("limit"),
                "tool_call": m.get("tool_call"), "reasoning": m.get("reasoning"),
            }
    return catalog


def main():
    bootstrap = "--bootstrap" in sys.argv
    catalog = load_catalog()

    if bootstrap or not os.path.exists(SNAPSHOT):
        with open(SNAPSHOT + (".tmp" if not bootstrap else ""), "w") as f:
            json.dump(catalog, f)
        os.replace(SNAPSHOT + (".tmp" if not bootstrap else ""), SNAPSHOT)
        print(f"detect: bootstrap snapshot written ({len(catalog)} identities) — no proposals")
        return 0

    with open(SNAPSHOT) as f:
        prev = json.load(f)
    new_ids = sorted(set(catalog) - set(prev))

    if new_ids:
        with open(EVENTS, "a") as f:
            for mid in new_ids:
                f.write(json.dumps({"detected_at": __import__("datetime").datetime
                                    .now().isoformat(timespec="seconds"),
                                    "identity": mid}) + "\n")

    # candidates = new identities outside watched families and non-experimental
    candidates = {}
    for mid in new_ids:
        model_id = catalog[mid]["model_id"]
        if any(k in model_id for k in SKIP):
            continue
        if any(model_id.startswith(fam) for fam in WATCH_FAMILIES):
            continue  # staleness-checker territory
        candidates[mid] = catalog[mid]

    if candidates:
        with open(CANDIDATES + ".tmp", "w") as f:
            json.dump(candidates, f, indent=1)
        os.replace(CANDIDATES + ".tmp", CANDIDATES)
        print(f"detect: {len(new_ids)} new identity(ies), {len(candidates)} candidate(s) -> {CANDIDATES}")
    else:
        if os.path.exists(CANDIDATES):
            os.remove(CANDIDATES)  # consumed/resolved elsewhere
        print(f"detect: {len(new_ids)} new identity(ies), 0 candidates")

    # snapshot advances only after the diff is recorded
    tmp = SNAPSHOT + ".tmp"
    with open(tmp, "w") as f:
        json.dump(catalog, f)
    os.replace(tmp, SNAPSHOT)
    return 0


if __name__ == "__main__":
    sys.exit(main())
