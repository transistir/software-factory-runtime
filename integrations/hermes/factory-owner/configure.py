#!/usr/bin/env python3
"""Installs or updates this template in one Hermes profile. Safe to run again. Never reads or prints a secret.

  <hermes venv>/bin/python configure.py ~/.hermes/profiles/<name>

It first copies what it replaces to backups/. It does not touch .env, project.toml or the worker's notes, and it does not restart anything.
"""
import pathlib
import shutil
import sys
import time

from ruamel.yaml import YAML

SRC = pathlib.Path(__file__).resolve().parent
PARTS = ("SOUL.md", "plugins/factory-channel", "skills/factory-ops", "distribution.yaml", "project.example.toml", "asks.example.toml")

profile = pathlib.Path(sys.argv[1]).expanduser().resolve()
if not (profile / "config.yaml").exists():
    sys.exit("not a Hermes profile: config.yaml is missing")
keep = profile / "backups" / ("factory-owner-" + time.strftime("%Y%m%dT%H%M%S"))
keep.mkdir(parents=True)
shutil.copy2(profile / "config.yaml", keep / "config.yaml")
for part in PARTS:
    src, dst = SRC / part, profile / part
    if dst.exists():
        (keep / part).parent.mkdir(parents=True, exist_ok=True)
        shutil.move(str(dst), str(keep / part))
    dst.parent.mkdir(parents=True, exist_ok=True)
    if src.is_dir():
        shutil.copytree(src, dst, ignore=shutil.ignore_patterns("__pycache__"))
    else:
        shutil.copy2(src, dst)

y = YAML(typ="rt")
y.width = 4096
c = y.load((profile / "config.yaml").read_text())
for path, value in {
    "toolsets": ["factory", "skills"], "platform_toolsets": {"cli": ["factory", "skills"], "telegram": ["factory", "skills"]},
    "plugins": {"enabled": ["factory-channel"]}, "skills.external_dirs": [], "skills.creation_nudge_interval": 0, "curator.enabled": False,
    "agent.max_turns": 12, "agent.gateway_timeout": 600, "agent.environment_probe": False, "agent.personalities": {},
    "approvals": {"mode": "manual", "timeout": 60, "cron_mode": "deny"}, "stt.provider": "groq", "stt.groq": {"model": "whisper-large-v3-turbo"},
    "voice.auto_tts": False, "memory.memory_enabled": False, "memory.user_profile_enabled": False, "display.tool_progress": "off",
    "display.interim_assistant_messages": False, "display.busy_input_mode": "queue", "display.busy_ack_detail": False,
    "fallback_providers": [{"provider": "opencode-go", "model": "deepseek-v4.1-flash"}], "session_reset": {"mode": "idle", "idle_minutes": 720, "at_hour": 4},
    "gateway.standalone": True,
}.items():
    *sections, key = path.split(".")
    node = c
    for s in sections:
        node = node.setdefault(s, {})
    node[key] = value
with (profile / "config.yaml").open("w") as f:
    y.dump(c, f)
print(f"installed in {profile}\nbackup in {keep}")
if not (profile / "project.toml").exists():
    print("next: copy project.example.toml to project.toml and fill it in")
