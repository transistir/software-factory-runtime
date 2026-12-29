#!/usr/bin/env python3
"""Stage 2: benchmark fetch for model-fit candidates (docs/model-fit-pipeline-spec.md).

Sources (owner-selected coding suites): SWE-bench_Verified, Deep-SWE,
SWE-bench_Pro via the HF leaderboard API (verified, no auth). OpenEvals
parquet cross-check deliberately deferred — HF covers all three suites.

Identity resolution: exact modelId match first; infra/model-alias-map.yaml
(version-controlled) second; anything else stays UNRESOLVED — fuzzy matches
are recorded as candidates but NEVER scored.
Cache: state/bench-cache.json, TTL 7d, negative retry 2d.
"""
import json, os, sys, urllib.request, datetime

FACTORY = os.path.expanduser("~/dev/factory")
CANDIDATES = os.path.join(FACTORY, "state", "model-fit-candidates.json")
CACHE = os.path.join(FACTORY, "state", "bench-cache.json")
ALIAS = os.path.join(FACTORY, "infra", "model-alias-map.yaml")

DATASETS = ["SWE-bench/SWE-bench_Verified", "datacurve/deep-swe", "ScaleAI/SWE-bench_Pro"]
TTL_OK = datetime.timedelta(days=7)
TTL_NEG = datetime.timedelta(days=2)


def load_json(path, default):
    try:
        with open(path) as f:
            return json.load(f)
    except (FileNotFoundError, ValueError):
        return default


def fetch_leaderboard(dataset):
    url = f"https://huggingface.co/api/datasets/{dataset}/leaderboard"
    req = urllib.request.Request(url, headers={"User-Agent": "factory-bench/1.0"})
    rows = json.load(urllib.request.urlopen(req, timeout=30))
    out = {}
    for r in rows:
        mid = r.get("modelId")
        src = r.get("source") or {}
        if mid:
            out[mid] = {"value": r.get("value"), "rank": r.get("rank"),
                        "verified": r.get("verified"), "source": src.get("url")}
    return out


def load_alias_map():
    """Optional YAML: {candidate_substring: hf_model_id}. Parse without PyYAML
    dependency (flat mapping only)."""
    aliases = {}
    try:
        with open(ALIAS) as f:
            for line in f:
                line = line.split("#", 1)[0].strip()
                if ":" in line and line.startswith('"'):
                    k, v = line.split(":", 1)
                    aliases[k.strip().strip('"')] = v.strip().strip('"')
    except FileNotFoundError:
        pass
    return aliases


def resolve(candidate_id, model_id, lb_model_ids, aliases):
    """Returns (hf_model_id | None, resolution). Exact = candidate full id or
    bare model_id present verbatim in the leaderboard's modelId set."""
    if model_id in lb_model_ids:
        return model_id, "exact"
    if candidate_id in lb_model_ids:
        return candidate_id, "exact"
    for hf_id, mapping in aliases.items():
        if mapping in lb_model_ids and (model_id == hf_id or model_id.startswith(hf_id)):
            return mapping, "alias"
    return None, "unresolved"


def main():
    try:
        with open(CANDIDATES) as f:
            candidates = json.load(f)
        if "candidates" in candidates and isinstance(candidates["candidates"], dict):
            candidates = candidates["candidates"]  # tolerate wrapper form
    except FileNotFoundError:
        print("bench: no candidates — nothing to do")
        return 0

    cache = load_json(CACHE, {})
    aliases = load_alias_map()
    now = datetime.datetime.now()
    results = {}

    for cid, meta in candidates.items():
        scores, identity = {}, {"resolution": "unresolved", "candidates": []}
        for ds in DATASETS:
            # key on the FULL candidate identity: two candidates sharing a bare
            # model_id must never share cached scores (sol r2 blocker)
            key = f"{ds}::{cid}"
            ent = cache.get(key)
            fresh = ent and (now - datetime.datetime.fromisoformat(ent["fetched_at"])) < (
                TTL_OK if ent.get("found") else TTL_NEG)
            if fresh:
                if ent.get("found"):
                    scores[ds] = ent["score"]
                    # restore identity from cache too — a cache-hit night must
                    # produce the same resolution as the fetch night (sonnet r2)
                    identity["resolution"] = ent.get("resolution", "exact")
                    if ent.get("hf_model_id"):
                        identity["hf_model_id"] = ent["hf_model_id"]
                continue
            try:
                lb = fetch_leaderboard(ds)
            except Exception as e:
                scores_unavailable = True
                print(f"bench: {ds} fetch failed ({e}) — marked unavailable")
                cache[key] = {"found": False, "error": str(e)[:120],
                              "fetched_at": now.isoformat(timespec="seconds")}
                continue
            hf_id, res = resolve(cid, meta["model_id"], set(lb), aliases)
            if res == "unresolved":
                # record match candidates for the human, attach nothing
                import difflib
                close = difflib.get_close_matches(meta["model_id"].split("/")[-1],
                                                  [m.split("/")[-1] for m in lb], n=3, cutoff=0.6)
                identity["candidates"] = close
                cache[key] = {"found": False, "reason": "identity unresolved",
                              "fetched_at": now.isoformat(timespec="seconds")}
                continue
            identity["resolution"] = res if identity["resolution"] == "unresolved" else identity["resolution"]
            identity["hf_model_id"] = hf_id
            score = {"value": (lb[hf_id] or {}).get("value"), "rank": (lb[hf_id] or {}).get("rank"),
                     "verified": (lb[hf_id] or {}).get("verified"), "source": (lb[hf_id] or {}).get("source")}
            scores[ds] = score
            cache[key] = {"found": True, "score": score, "resolution": res,
                          "hf_model_id": hf_id,
                          "fetched_at": now.isoformat(timespec="seconds")}

        results[cid] = {"identity": identity, "scores": scores,
                        "all_sources_unavailable": all(
                            cache.get(f"{ds}::{cid}", {}).get("error")
                            for ds in DATASETS) if scores == {} else False}

    tmp = CANDIDATES + ".scored"
    with open(tmp, "w") as f:
        json.dump({"candidates": candidates, "bench": results}, f, indent=1)
    os.replace(tmp, CANDIDATES + ".scored")
    ctmp = CACHE + ".tmp"
    with open(ctmp, "w") as f:
        json.dump(cache, f)
    os.replace(ctmp, CACHE)
    resolved = sum(1 for r in results.values() if r["identity"]["resolution"] != "unresolved")
    print(f"bench: {len(results)} candidate(s) processed, {resolved} identity-resolved")
    return 0


if __name__ == "__main__":
    sys.exit(main())
