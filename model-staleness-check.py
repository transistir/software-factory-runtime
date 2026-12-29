#!/usr/bin/env python3
"""Daily: compare factory model pins (model-policy.yaml, harness-state) against
models.dev catalog. Flags pins that are not the latest generation for their family.
Proposes only — never touches routing. No-op runs (all pins current) write a heartbeat
line to the log instead of a .proposed file, so the human queue only ever contains
actionable proposals (Opus decision 2c, 2026-09-24)."""
import json, os, re, urllib.request, sys

OUT = os.path.expanduser("~/dev/factory/state/model-staleness.proposed")
URL = "https://models.dev/api.json"

# our pins: provider → family prefix → current pinned id
WATCH = [
    ("anthropic", "claude-opus", "claude-opus-5-5"),       # senior reviewer
    ("openai",    "gpt-6",       "gpt-6.1-sol"),            # single co-reviewer, medium effort (astra dropped per owner 2026-10-02)
    ("zai",       "glm-5",       "glm-5.3-flash"),          # junior + orchestrator
    # deepseek fallback pinned to v4.1-flash (latest flash gen, via opencode-go).
    # Cross-tier flags suppressed: pro-tier is a deliberate cost choice, not staleness.
    ("opencode",  "deepseek-v4",  "deepseek-v4.1-flash"),    # fallback (family wide enough to see v4.2+)
]

def main():
    req = urllib.request.Request(URL, headers={"User-Agent": "factory-staleness/1.0"})
    data = json.load(urllib.request.urlopen(req, timeout=30))
    ts = __import__("datetime").datetime.now().isoformat(timespec="seconds")
    lines = ["version: 1", f"checked_at: '{ts}'", "findings:"]
    stale = 0
    for provider, family, pinned in WATCH:
        models = data.get(provider, {}).get("models", {})
        skip = ("vision", "turbo", "image", "audio", "preview", "exp", "omni", "computer")
        gens = sorted((m for m in models
                       if m.startswith(family)
                       and not any(k in m for k in skip)),
                      key=lambda m: tuple(int(p) if p.isdigit() else p
                                          for p in re.split(r"(\d+)", m)))
        latest = gens[-1] if gens else None
        status = None
        if not latest:
            # provider/family missing from catalog = NOT_FOUND, not "current"
            # (opus r2 blocker 4: a renamed provider must not trigger proposal deletion)
            stale += 1
            status = "NOT_FOUND — provider/family absent from models.dev"
        else:
            # same numeric generation = current (flash/pro/vision variants aren't upgrades).
            # e.g. glm-5.3-flash vs glm-5.3-flashx: same gen. deepseek-v4-pro vs v4.1-flash: different gen.
            # dash minors count: opus-5-5 vs opus-5-6 differ; date suffixes (-20260301) ignored
            def gen_norm(m):
                match = re.match(r"^\D*(\d+(?:[.-]\d+)*)", m)
                if not match:
                    return ()
                return tuple(int(x) for x in re.split(r"[.-]", match.group(1))
                             if len(x) < 8)
            ok = gen_norm(pinned) == gen_norm(latest)
            if not ok:
                stale += 1
            status = "current" if ok else "STALE — propose migration, human merges"
        lines.append(f"  - provider: {provider}")
        lines.append(f"    family: {family}")
        lines.append(f"    pinned: {pinned}")
        lines.append(f"    latest_catalog: {latest or 'NOT_FOUND'}")
        lines.append(f"    status: {status}")
    if stale:
        os.makedirs(os.path.dirname(OUT), exist_ok=True)
        open(OUT, "w").write("\n".join(lines) + "\n")
        print(f"staleness check: {stale} STALE pin(s) — proposal written: {OUT}")
    else:
        if os.path.exists(OUT):
            os.remove(OUT)  # stale proposal resolved elsewhere — don't leave a no-op queue entry
        print(f"staleness heartbeat: 0 stale, {len(WATCH)} watched, all pins current — no proposal written")
    return 0

if __name__ == "__main__":
    sys.exit(main())
