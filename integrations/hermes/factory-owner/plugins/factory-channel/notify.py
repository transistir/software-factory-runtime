#!/usr/bin/env python3
"""Sends the owner each new request once, a morning overview, and the few worker events that matter.

Runs beside the bot: python3 notify.py. Urgent requests go at once, outside quiet hours. The rest wait for the morning.
It also keeps the GitHub reading fresh, so that cards open quickly.
"""
from __future__ import annotations

import re
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import cards  # noqa: E402
import core  # noqa: E402

EVENTS = (
    (r"goal reported done", "🏁 The worker says the goal is finished. Check the proof."),
    (r"4 failed shifts", "🔴 The worker failed four times in a row. It tries again in 2 hours."),
    (r"both accounts at their limit until (\S+ \d\d:\d\d)", "🟠 Both Claude plans are at their limit. Work starts again at {}."),
    (r"disk under", "🔴 Work stopped: less than 2 GB is free on the server. It starts again by itself when there is space."),
    (r"only owner items left", "🟠 The worker has nothing left to do without you."),
)
REPEAT = 6 * 3600


def quiet(now: str, start: str, end: str) -> bool:
    return start <= now or now < end if start > end else start <= now < end


def load() -> dict:
    log = core.home() / "relay/relay.log"
    return core._json(core.home() / "relay/notify-state.json", {"sent": [], "log": log.stat().st_size if log.exists() else 0, "events": {}, "digest": "", "errors": ""})


def save(st: dict) -> None:
    core._write(core.home() / "relay/notify-state.json", core.json.dumps(st))


def step(st: dict, now: float | None = None) -> None:
    now = now or time.time()
    clock, day = time.strftime("%H:%M", time.localtime(now)), time.strftime("%F", time.localtime(now))
    d = core.cfg()["digest"]
    core.github()

    try:
        good, bad = core.load_asks()
        bad += [f"ask {a['id']}: its card is too long for one message: shorten it, or use fewer links and #numbers" for a in good if cards.TOO_LONG in cards.item(a)[0]]
        errors = "\n".join(bad)
        if errors != st["errors"]:  # the worker reads this file and repairs its request
            core._write(core.home() / "asks-errors.txt", errors + "\n" if errors else "")
            st["errors"] = errors

        if not quiet(clock, d["quiet_from"], d["quiet_to"]):
            asks = core.open_asks()
            new = [a for a in asks if a["when"] == "now" and a["key"] not in st["sent"]]
            f = core.home() / "asks.toml"
            if new and now - f.stat().st_mtime > 60 and len([a for a in asks if a["key"] in st["sent"]]) < d["max_open"]:
                a = new[0]
                if cards.show(f"item:{a['id']}"):
                    st["sent"].append(a["key"])
            if clock >= d["at"] and st["digest"] != day and cards.show("overview"):
                st["digest"] = day
        st["index_error"] = ""
    except core.AnswerIndexError as e:
        if st.get("index_error") != str(e) and core.send((cards.esc(str(e)), [cards.NAV()])):
            st["index_error"] = str(e)

    log = core.home() / "relay/relay.log"
    if log.exists():
        with log.open("rb") as h:
            h.seek(st["log"] if st["log"] <= log.stat().st_size else 0)
            text = h.read()
        for line in text.decode(errors="replace").splitlines():
            for rx, say in EVENTS:
                m = re.search(rx, line)
                if m and now - st["events"].get(rx, 0) > REPEAT:
                    if core.send((say.format(*m.groups()), [cards.NAV()])):
                        st["events"][rx] = now
        st["log"] = log.stat().st_size if not text else (st["log"] if st["log"] <= log.stat().st_size else 0) + len(text)
    save(st)


if __name__ == "__main__":
    state = load()
    while True:
        try:
            step(state)
        except Exception as e:
            print(time.strftime("%F %T"), "error:", type(e).__name__, flush=True)
        time.sleep(30)
