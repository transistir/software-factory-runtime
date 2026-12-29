# Changelog — factory-runtime

## [2026.09.23] — initial release
- runtime_state.py: provider availability (cooldown, inflight cap, flock)
- work_ledger.py: task/lane/lease ledger + stale-lease recovery (evals P2a–P2c)
- factory-detect.py: 11-provider detection → machine-profile.proposed
- model-catalog-discover.py: daily OpenRouter+NVIDIA discovery (proposes only)
- reboot-reconcile.sh: @reboot symlink fix, checkout inventory, lease recovery
- judge/: Jev System One seam (fail-closed), work-done-check, auto-resume (3-iter cap), pr-ready-wait
- eval/eval-harness.sh: 24 probes, ~0 LLM tokens
- **Compatible with skills release [2026.09.23](https://github.com/transistir/skills/tree/2026.09.23) (commit 3af1f32)**
