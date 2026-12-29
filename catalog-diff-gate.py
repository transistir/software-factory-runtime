#!/usr/bin/env python3
"""Catalog diff-gate (Opus decision 2b, 2026-09-24; hardened per opus r2): the daily
model-catalog.proposed merges into the live catalog ONLY when the change is strictly
price-only (<20% per model vs the last HUMAN-MERGED baseline, all other fields
identical, no removals, no renames, no fetch errors). Anything else stays in the
human queue (rc=1); a missing proposal is a no-op (rc=0). Never touches routing/policy.
Baseline drift guard: the price baseline is the snapshot from the last gate PASS,
so repeated 19% daily drift cannot stack silently without a human noticing."""
import os, sys, json, yaml, datetime, hashlib

STATE = os.path.expanduser("~/dev/factory/state")
CATALOG = os.path.join(STATE, "model-catalog.yaml")
PROP = CATALOG + ".proposed"
BASELINE = os.path.join(STATE, "catalog-gate-baseline.json")  # last approved snapshot
MAX_PRICE_MOVE = 0.20
PRICE_FIELDS = ("prompt_usd_per_mtok", "completion_usd_per_mtok")


def live_sha():
    with open(CATALOG, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


QUEUED = os.path.join(STATE, "catalog-gate-queued.json")  # ids seen in blocked proposals


def read_queued():
    try:
        with open(QUEUED) as f:
            q = json.load(f)
        return q if isinstance(q, dict) else {}
    except (FileNotFoundError, ValueError):
        return {}


def write_queued(q):
    qtmp = QUEUED + f".tmp.{os.getpid()}"
    with open(qtmp, "w") as f:
        json.dump(q, f)
        f.flush()
        os.fsync(f.fileno())
    os.replace(qtmp, QUEUED)


def record_queued(prop):
    """Persist every id in a blocked proposal: provably upstream, so they can never
    be reclassified as private human entries later (opus r6/r7)."""
    q = read_queued()
    for p in ("openrouter", "nvidia"):
        q[p] = sorted(set(q.get(p, [])) | set(entries(prop.get(p))))
    write_queued(q)


def load(path):
    try:
        with open(path) as f:
            return yaml.safe_load(f) or {}
    except FileNotFoundError:
        return None
    except Exception as e:
        print(f"GATE-BLOCK: cannot parse {path}: {e}")
        return None


def entries(entry):
    """Non-error model dicts from a provider block."""
    return {mid: m for mid, m in (entry or {}).items()
            if mid != "_error" and isinstance(m, dict)}


def bad_price(v):
    return not isinstance(v, (int, float)) or v != v or v in (float("inf"), float("-inf"))


def price_move_exceeds(new_vals, old_vals):
    for new, old in zip(new_vals, old_vals):
        if new is None or old is None or bad_price(new) or bad_price(old):
            return True
        if old == 0:
            if new != 0:
                return True
        elif round(abs(new - old) / abs(old), 10) >= MAX_PRICE_MOVE:
            return True
    return False


def gate_provider(name, prev_map, new_map, reason):
    removed = sorted(set(prev_map) - set(new_map))
    added = sorted(set(new_map) - set(prev_map))
    if removed:
        reason.append(f"{name}: models removed {removed[:5]}")
    if added:
        reason.append(f"{name}: new models need review {added[:5]}")
    for mid in sorted(set(prev_map) & set(new_map)):
        p, n = prev_map[mid], new_map[mid]
        if ({k: v for k, v in n.items() if k not in PRICE_FIELDS} !=
                {k: v for k, v in p.items() if k not in PRICE_FIELDS}):
            reason.append(f"{name}: non-price field changed on {mid}")
        elif any(f in n or f in p for f in PRICE_FIELDS):
            # price check only meaningful when the model carries price fields at all
            # (e.g. nvidia entries are link-only: {'pricing': 'see docs'})
            if price_move_exceeds([n.get(f) for f in PRICE_FIELDS],
                                  [p.get(f) for f in PRICE_FIELDS]):
                reason.append(f"{name}: price move >={int(MAX_PRICE_MOVE*100)}% on {mid}")


def main():
    prop = load(PROP)
    if prop is None and not os.path.exists(PROP):
        print("GATE-NOOP: no proposal to gate")
        return 0
    if prop is None:
        return 2
    live = load(CATALOG) if os.path.exists(CATALOG) else {}
    if live is None:
        return 2

    # fetch errors never merge (opus r2 blocker 3); record ids first so a model the
    # human approved from an error-blocked proposal can't become private later (r7)
    for prov in ("openrouter", "nvidia"):
        if "_error" in (prop.get(prov) or {}):
            record_queued(prop)
            print(f"GATE-BLOCK: {prov} fetch error in proposal — stays in queue")
            return 1

    # baseline = snapshot of last approved state (opus r2 should-fix 1: no drift stacking)
    human_added = {"openrouter": {}, "nvidia": {}}
    human_rebaseline = False
    baseline = None
    if os.path.exists(BASELINE):
        try:
            with open(BASELINE) as f:
                baseline = json.load(f)
            # a human-edited live catalog invalidates the auto-baseline -> rebaseline from
            # live. Models in live but NOT in the previous approved snapshot were added by
            # the human's hand-edit: carried forward into the proposal so a gate PASS can
            # never erase them, and exempted from the removal check (opus r4 blocker).
            if baseline.get("live_sha") and \
               baseline["live_sha"] != live_sha():
                print("GATE-INFO: live catalog changed since last gate pass (human edit?) — rebaselining")
                for prov in human_added:
                    prev_models = baseline.get(prov) or {}
                    prop_models = entries(prop.get(prov))
                    # ids seen in earlier BLOCKED proposals came from upstream: even if
                    # the human approved them by merging, and the current fetch has
                    # since dropped them, they must not be marked private (opus r6)
                    ever_queued = set(read_queued().get(prov, []))
                    # Only PRIVATE human entries qualify (in live, absent from the
                    # previous approved baseline, the current proposal, and every
                    # previously blocked proposal). Anything else stays a normal
                    # compared model.
                    for mid, m in entries(live.get(prov)).items():
                        if mid not in prev_models and mid not in prop_models \
                                and mid not in ever_queued:
                            human_added[prov][mid] = m
                baseline = None
                human_rebaseline = True
        except Exception:
            baseline = None
    if not baseline:
        baseline = {"openrouter": entries(live.get("openrouter")),
                    "nvidia": entries(live.get("nvidia"))}
    else:
        # previously recognized human additions stay exempt from removal checks:
        # provider fetches never contain private/manual entries, so they would
        # otherwise re-flag "models removed" on every later run. If upstream later
        # publishes the same id, it graduates to a normal compared model.
        for prov in human_added:
            for mid in (baseline.get("human_added", {}) or {}).get(prov, {}):
                if mid in (baseline.get(prov) or {}) and mid not in entries(prop.get(prov)):
                    human_added[prov][mid] = baseline[prov][mid]

    # human-added entries are excluded from the comparison entirely: they are not
    # upstream models (provider fetches never contain them) and were pre-approved by
    # the human's hand-edit. Only genuine upstream churn blocks. They are re-merged
    # into the published catalog and the baseline snapshot after the gate passes.
    baseline_for_removal = {p: {mid: m for mid, m in (baseline.get(p) or {}).items()
                                if mid not in human_added.get(p, {})}
                            for p in ("openrouter", "nvidia")}

    reason = []
    gate_provider("openrouter", baseline_for_removal.get("openrouter") or {},
                  entries(prop.get("openrouter")), reason)
    gate_provider("nvidia", baseline_for_removal.get("nvidia") or {},
                  entries(prop.get("nvidia")), reason)
    if reason:
        print("GATE-BLOCK: " + "; ".join(reason) + " — proposal stays in human queue")
        # record every id seen in a blocked proposal: these provably came from upstream,
        # so they can never be reclassified as private human entries later (opus r6)
        record_queued(prop)
        return 1

    for prov in human_added:
        if human_added[prov]:
            prop.setdefault(prov, {}).update(human_added[prov])

    # preserve top-level keys the human added to the live catalog (notes, extra
    # providers); the proposal only carries provider blocks + refresh metadata
    for k, v in live.items():
        prop.setdefault(k, v)
    prop["merged_at"] = datetime.datetime.now().isoformat(timespec="seconds")
    prop["merge_note"] = f"auto-merged: price-only diff <{int(MAX_PRICE_MOVE*100)}% vs baseline"
    tmp = CATALOG + f".tmp.{os.getpid()}"
    with open(tmp, "w") as f:
        yaml.safe_dump(prop, f, sort_keys=False)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, CATALOG)
    os.remove(PROP)
    # baseline snapshot: tagged with the sha of the catalog we just published. If a human
    # hand-edits the live catalog later (adds models etc.), the sha mismatch invalidates
    # the baseline -> the gate rebaselines from live (opus r3 blocker 2).
    current_sha = live_sha()
    btmp = BASELINE + f".tmp.{os.getpid()}"
    with open(btmp, "w") as f:
        json.dump({"openrouter": entries(prop.get("openrouter")),
                   "nvidia": entries(prop.get("nvidia")),
                   "human_added": {p: {mid: m for mid, m in human_added.get(p, {}).items()}
                                   for p in ("openrouter", "nvidia")},
                   "live_sha": current_sha,
                   "blessed_at": prop["merged_at"]}, f)
        f.flush()
        os.fsync(f.fileno())
    os.replace(btmp, BASELINE)
    if os.path.exists(QUEUED):
        os.remove(QUEUED)  # a PASS validates current upstream state; queued record reset
    print(f"GATE-PASS: merged price-only refresh -> {CATALOG}; proposal consumed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
