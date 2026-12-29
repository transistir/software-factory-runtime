"""Settings of one project (project.toml). Product facts and dials only: no secret belongs here."""
from __future__ import annotations

import os
import tomllib
from pathlib import Path

DEFAULTS = {
    "project": {"name": "", "repo": "", "home": "", "checkout": "", "goal": ""},
    "owner": {"telegram_id": "", "github": ""},
    "docs": {"handoff": "handoff.md", "proof": "proof.md", "answers": "answers.md"},
    "gates": {"review_bot": "chatgpt-codex-connector", "senior_reviews": 2, "senior_reviewers": [], "optional_check": "(not required)", "rules_url": ""},
    "digest": {"at": "09:00", "quiet_from": "22:00", "quiet_to": "07:00", "max_open": 5},
    "worker": {"start": "", "think": []},
}


def path() -> Path:
    return Path(os.environ.get("FACTORY_PROJECT") or Path(__file__).resolve().parents[2] / "project.toml")


def load(p: Path | None = None) -> dict:
    data = tomllib.loads((p or path()).read_text())
    if data.pop("schema_version", None) != 1:
        raise ValueError("project.toml: schema_version must be 1")
    out = {k: dict(v) for k, v in DEFAULTS.items()}
    for section, values in data.items():
        if section not in out:
            raise ValueError(f"project.toml: unknown section [{section}]")
        for key, value in values.items():
            if key not in out[section]:
                raise ValueError(f"project.toml: unknown key {section}.{key}")
            if type(value) is not type(DEFAULTS[section][key]):
                raise ValueError(f"project.toml: {section}.{key} has the wrong type")
            out[section][key] = value
    for section, key in (("project", "name"), ("project", "repo"), ("project", "home"), ("owner", "telegram_id")):
        if not out[section][key]:
            raise ValueError(f"project.toml: {section}.{key} is required")
    return out
