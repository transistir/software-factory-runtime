# Spec: nightly model-discovery → benchmark fetch → Jev classification → proposal

Converged architecture, debated and approved by Sonnet 5.5 + GPT-6.1-sol(low),
owner decisions applied (2026-10-02): classifier = gpt-6.1-sol @ low;
suites = coding-only (SWE-bench Verified, Deep-SWE, SWE-bench Pro).

## Pipeline (one script per stage, chained in the existing 06:17 cron after staleness)

### 1. Detect — `model-detect-new.py`
- Persist models.dev snapshot: `state/catalog-snapshot.json` (dict keyed by `(provider, model_id)`).
- Diff today vs snapshot. **Every new identity is recorded** in `state/model-events.jsonl`
  (append-only) regardless of WATCH/family — this closes the gpt-7/glm-6 rename gap.
- WATCH-family entries → staleness-style STALE proposals (existing path).
- Non-WATCH new identities → candidates for benchmark fetch.
- Bootstrap: first run persists snapshot WITHOUT proposing the whole catalog
  (`--bootstrap` writes snapshot, logs count, exits).
- Dedupe: proposal per `(candidate_id, evidence_version)`; re-runs never fork history.

### 2. Fetch benchmarks — `model-bench-fetch.py`
- Sources, ranked: (1) HF leaderboard API `GET /api/datasets/{ds}/leaderboard`
  for exactly three suites: `SWE-bench/SWE-bench_Verified`,
  `datacurve/deep-swe`, `ScaleAI/SWE-bench_Pro`. (2) OpenEvals/leaderboard-data
  parquet as cross-check fallback. OpenRouter: not used (no org key).
- ID resolution: exact `modelId` match first; else alias map
  `infra/model-alias-map.yaml` (version-controlled, git-reviewed) — fuzzy
  normalized-name matching produces *match candidates only*, written to the
  proposal as `identity: unresolved` with candidate list. **Never attach scores
  without exact or alias-map-resolved identity.**
- Cache `state/bench-cache.json` keyed `(source, dataset, modelId)`, TTL 7 days;
  negative lookups retried after 2 days (launch-day scores arrive late).
- Preserve per-score metadata: value, rank, verified, source url, fetched_at.
- Conflicting scores for same model+suite are NOT collapsed — all preserved.

### 3. Classify — `model-classify.py`
- Jev typed call, classifier `gpt-6.1-sol` via codex exec, `model_reasoning_effort=low`,
  read-only. Pinned independently of routing changes.
- Input: candidate model metadata (models.dev) + fetched scores + incumbent
  models per tier (from harness-state) + policy criteria.
- Typed output schema (validated mechanically; invalid → status `insufficient_evidence`):
  `{model_id, status: classified|insufficient_evidence,
    suggested_roles: [junior|co_reviewer|senior|fallback|orchestrator],
    confidence: 0-1, evidence_refs: [...], missing_evidence: [...],
    rationale: str, required_probes: [...]}`
- Multiple roles allowed. Confidence advisory, never a promotion threshold.
- Failures → proposal emitted with status `insufficient_evidence`, raw evidence
  attached; detection/classification failures never block each other.

### 4. Propose — merged into (3)'s output write
- Advisory YAML per candidate: `state/model-fit-proposals/<slug>.proposed.yaml`.
  Same human queue pattern as staleness/catalog gates. `auto_promote: never`
  untouched; routing files never touched by this pipeline.
- Fields: schema_version, checked_at, candidate, identity_resolution
  (exact|alias|unresolved+candidates), scores (with source urls + verified flags),
  classifier (model, effort, confidence, rationale, suggested_roles,
  required_probes), evidence_version, dedupe key.

## Failure modes (fail-closed, degrade visibly)
- models.dev down → stage 1 exits non-zero, cron log shows it, no stale-overwrite.
- HF down → scores section `unavailable: true`, retry next night; discovery signal preserved in model-events.jsonl.
- No scores found anywhere → proposal still emitted, `status: insufficient_evidence`.
- Unresolved identity → `identity: unresolved`, scores omitted entirely.
- Classifier down/invalid output → evidence-only proposal.

## Eval probes (added to eval-harness.sh)
- X2: detection — synthetic models.dev diff containing a next-gen rename
  (`gpt-7`) → must appear in model-events and produce a candidate.
- X3: ID matching — fixed labeled pairs set; unresolved-identity must NOT attach scores.
- X4: schema validation — invalid classifier output → `insufficient_evidence`, not crash.

## Cron wiring
Existing 06:17 chain extended: discover → diff-gate → staleness → detect-new →
bench-fetch → classify. Each stage independent; failures logged per stage.
