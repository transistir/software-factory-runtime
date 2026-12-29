#!/usr/bin/env python3
"""Stage 3: Jev classification + advisory proposal (docs/model-fit-pipeline-spec.md).

Reads state/model-fit-candidates.json.scored (stage 2 output). For each
candidate: a typed gpt-6.1-sol@low call (codex exec, read-only) suggests
roles; output is validated mechanically; a proposal YAML lands in
state/model-fit-proposals/. Routing files are NEVER touched.
auto_promote: never — proposals are advisory for human merge.
"""
import json, os, subprocess, sys, datetime, re, hashlib

FACTORY = os.path.expanduser("~/dev/factory")
SCORED = os.path.join(FACTORY, "state", "model-fit-candidates.json.scored")
PROPOSALS = os.path.join(FACTORY, "state", "model-fit-proposals")
CLASSIFIER = "gpt-6.1-sol"
EFFORT = "low"

VALID_ROLES = {"junior", "co_reviewer", "senior", "fallback", "orchestrator"}

PROMPT_TMPL = """You are a model-fit classifier for a software factory. Suggest where this NEW model fits. Advisory only.

CANDIDATE: {cid}
metadata: {meta}
benchmarks: {scores}
identity_resolution: {identity}

CURRENT ROSTER (incumbents):
- senior reviewer: claude opus 5.5 (may_gate)
- co-reviewer: gpt-6.1-sol medium (may_verdict)
- junior implementer: glm-5.3-flash (may_draft)
- orchestrator: glm-5.3-flash, fallback deepseek-v4.1-flash

Policy criteria: junior = cheap + tool-call + fast; co_reviewer = strong reasoning + long context;
senior = highest judgment (rarely displaced); fallback = cheap availability backup;
orchestrator = cheap, fast, reliable for coordination.

Respond with EXACTLY one JSON object, no prose:
{{"model_id": "...", "status": "classified"|"insufficient_evidence",
"suggested_roles": ["junior"|"co_reviewer"|"senior"|"fallback"|"orchestrator", ...],
"confidence": 0.0-1.0, "evidence_refs": ["..."], "missing_evidence": ["..."],
"rationale": "<=120 words", "required_probes": ["..."]}}
Rules: unresolved identity -> status insufficient_evidence, suggested_roles [].
No scores and no tool_call metadata -> insufficient_evidence. Never suggest senior without verified top-tier scores."""


def call_classifier(prompt):
    codex = os.path.expanduser("~/.nvm/versions/node/v22.22.3/bin/codex")
    if not os.path.exists(codex):
        codex = "codex"  # fall back to PATH (cron sources ~/.zshrc)
    cmd = [codex, "exec", "-m", CLASSIFIER, "-c", f"model_reasoning_effort={EFFORT}",
           "-s", "read-only", "--skip-git-repo-check", "-C", "/tmp"]
    r = subprocess.run(cmd, input=prompt, capture_output=True, text=True, timeout=300)
    if r.returncode != 0:
        return None
    m = re.search(r"\{.*\}", r.stdout, re.S)
    if not m:
        return None
    try:
        return json.loads(m.group(0))
    except ValueError:
        return None


def validate(out, identity_resolution, has_scores):
    """Mechanical validation. Returns (normalized_dict | None)."""
    if not isinstance(out, dict):
        return None
    if out.get("status") not in ("classified", "insufficient_evidence"):
        return None
    roles = out.get("suggested_roles")
    if not isinstance(roles, list) or any(r not in VALID_ROLES for r in roles):
        return None
    try:
        conf = float(out.get("confidence", 0))
    except (TypeError, ValueError):
        return None
    if identity_resolution == "unresolved" or not has_scores:
        if out.get("status") != "insufficient_evidence" or roles:
            return None
    out["confidence"] = max(0.0, min(1.0, conf))
    return out


def yaml_quote(s):
    return "'" + str(s).replace("'", "''") + "'"


def main():
    try:
        with open(SCORED) as f:
            data = json.load(f)
    except FileNotFoundError:
        print("classify: no scored candidates — nothing to do")
        return 0

    os.makedirs(PROPOSALS, exist_ok=True)
    ts = datetime.datetime.now().isoformat(timespec="seconds")
    n_prop = 0
    for cid, bench in data["bench"].items():
        meta = data["candidates"][cid]
        has_scores = bool(bench["scores"])
        ident = bench["identity"]["resolution"]
        if not has_scores or ident == "unresolved":
            # guaranteed-reject: skip the classifier call entirely (sonnet r1 nit)
            out = None
        else:
            out = call_classifier(PROMPT_TMPL.format(cid=cid, meta=json.dumps(meta),
                                                     scores=json.dumps(bench["scores"]),
                                                     identity=ident))
        verdict = validate(out, ident, has_scores)
        if verdict is None:
            verdict = {"model_id": cid, "status": "insufficient_evidence",
                       "suggested_roles": [], "confidence": 0.0,
                       "evidence_refs": [], "missing_evidence": ["classifier output invalid/absent"],
                       "rationale": "", "required_probes": ["manual review"]}

        # dedupe key: stable hash of the evidence that produced this proposal.
        # A human can compare evidence_version across nights to see whether the
        # proposal reflects fresh evidence or a re-emit of stale evidence.
        evidence_version = hashlib.sha256(json.dumps(
            {"scores": bench["scores"], "meta": meta, "identity": bench["identity"]},
            sort_keys=True).encode()).hexdigest()[:16]

        slug = cid.replace("/", "__")
        prop = os.path.join(PROPOSALS, f"{slug}.proposed.yaml")
        lines = ["schema_version: 1",
                 f"evidence_version: {yaml_quote(evidence_version)}",
                 f"checked_at: {yaml_quote(ts)}",
                 "candidate:", f"  identity: {yaml_quote(cid)}",
                 f"  identity_resolution: {yaml_quote(ident)}",
                 f"  identity_candidates: {json.dumps(bench['identity'].get('candidates', []))}",
                 "scores:", f"  unavailable: {str(not has_scores).lower()}"]
        for ds, s in bench["scores"].items():
            lines += [f"  {ds.split('/')[-1]}:", f"    value: {s.get('value')}",
                      f"    rank: {s.get('rank')}", f"    verified: {str(bool(s.get('verified'))).lower()}",
                      f"    source: {yaml_quote(s.get('source') or '')}"]
        lines += ["classifier:", f"  model: {yaml_quote(CLASSIFIER)}",
                  f"  effort: {yaml_quote(EFFORT)}",
                  f"  status: {yaml_quote(verdict['status'])}",
                  f"  suggested_roles: {json.dumps(verdict['suggested_roles'])}",
                  f"  confidence: {verdict['confidence']}",
                  f"  rationale: {yaml_quote(verdict.get('rationale', ''))}",
                  f"  required_probes: {json.dumps(verdict.get('required_probes', []))}",
                  "  note: 'ADVISORY ONLY — auto_promote: never; human merge required'"]
        tmp = prop + ".tmp"
        with open(tmp, "w") as f:
            f.write("\n".join(lines) + "\n")
        os.replace(tmp, prop)
        n_prop += 1
        print(f"classify: proposal written {prop} ({verdict['status']}, roles={verdict['suggested_roles']})")

    os.remove(SCORED)  # consumed
    print(f"classify: {n_prop} proposal(s) in {PROPOSALS}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
