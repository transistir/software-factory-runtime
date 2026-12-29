# factory-runtime

Machine-level runtime infrastructure for the transistir software factory. Lives at
`~/dev/factory/infra/` (this checkout); the skills repo (`transistir/skills`) holds
the policy/dispatch/telemetry/sync code that ships with skills releases — this repo
holds everything that is per-machine and stateful.

## Components

- `runtime_state.py` — provider availability (cooldowns, inflight caps, flocked RMW)
- `work_ledger.py` — task/lane/lease ledger (SQLite WAL) + stale-lease recovery
- `factory-detect.py` — probe providers → `state/machine-profile.yaml.proposed`
- `model-catalog-discover.py` — daily model+price discovery (proposes only)
- `reboot-reconcile.sh` — @reboot: fix symlink, inventory checkouts, recover leases
- `judge/` — Jev (System One) seam: `judge.py` (calibrated Noul/Choice/Score,
  fail-closed), `work-done-check.py` + `auto-resume.sh` (capped auto-resume),
  `pr-ready-wait.sh` (review-thread readiness loop)
- `eval/eval-harness.sh` — 20-probe eval suite (~0 LLM tokens; `EVAL_LIVE_JEV=1`
  gates the live Jev call)

## Conventions

- Jev advises, never gates/merges — deterministic code owns all gate arithmetic.
- State lives in `~/dev/factory/state/` (gitignored: secrets/ephemeral); schema
  changes go through this repo with a test.
- All dispatch goes through `skills/infra/dispatch-denylist/factory-dispatch.sh`.
- Changes: glm-5.3 drafts, Opus 5.5 + GPT-6-Astra dual review, date-tagged releases
  with CHANGELOG entries (same discipline as transistir/skills).

## State files (not in git)

`state/runtime-state.json`, `state/work-ledger.db`, `state/machine-profile*.yaml`,
`runs/*.jsonl` — machine-local, recreate via the components above.

## License

Copyright (c) 2026 luandro and factory-runtime contributors

[GNU Affero General Public License, version 3 only](LICENSE) (`AGPL-3.0-only`). Anyone may use, change and share it.
Whoever offers a changed version to others, also over a network, must offer them its source under the same license.
