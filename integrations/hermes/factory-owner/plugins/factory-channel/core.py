"""Reads the worker's files and GitHub, and records the owner's decisions.

Nothing here approves, merges or runs a command chosen by a model.
"""
from __future__ import annotations

import fcntl
import hashlib
import json
import os
import re
import secrets
import shutil
import subprocess
import threading
import time
import tomllib
import urllib.request
from contextlib import contextmanager, suppress
from html import escape
from pathlib import Path

try:
    from . import settings
except ImportError:  # run as a script by notify.py
    import settings

_loaded: dict = {}


def cfg() -> dict:
    p = settings.path()
    key = (str(p), p.stat().st_mtime_ns)
    if key not in _loaded:
        value = settings.load(p)
        _loaded.clear()
        _loaded[key] = value
    return _loaded[key]


def home() -> Path:
    return Path(cfg()["project"]["home"]).expanduser()


def owner() -> str:
    return str(cfg()["owner"]["telegram_id"])


def owner_login() -> str:
    """The GitHub account the owner comments with."""
    return cfg()["owner"]["github"] or cfg()["project"]["repo"].split("/")[0]


def repo_url() -> str:
    return "https://github.com/" + cfg()["project"]["repo"]


def dry() -> bool:
    return bool(os.environ.get("FACTORY_DRY"))


SECRET = re.compile(r"\d{8,}:AA[\w-]{20,}|sk-[\w-]{16,}|gh[pousr]_\w{20,}|github_pat_\w+|AKIA[0-9A-Z]{16}|-----BEGIN|(?i:pass(word|wd)|senha|api[ _-]?key|secret)\s*(is|é|=|:)[\s:=]*\S{6,}")
PENDING_TTL = 1800
LONGEST = 3000  # characters of one decision, as sent: Telegram takes 4096, and nobody may confirm what was cut


def size(x) -> int:
    """How long the texts in x are once they are sent as HTML."""
    if isinstance(x, (dict, list)):
        return sum(map(size, x.values() if isinstance(x, dict) else x))
    return len(escape(x, quote=False)) if isinstance(x, str) else 0


def _read(path: Path, limit: int = 200_000) -> str:
    try:
        return path.read_text(errors="replace")[:limit]
    except OSError:
        return ""


def _tail(path: Path, limit: int = 200_000) -> str:
    """The last whole lines of a log that only grows, at most limit bytes."""
    try:
        with path.open("rb") as f:
            start = max(0, f.seek(0, os.SEEK_END) - limit)
            f.seek(start)
            data = f.read()
    except OSError:
        return ""
    return (data.partition(b"\n")[2] if start else data).decode(errors="replace")


def _write(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(path.name + "." + secrets.token_hex(3) + ".tmp")
    try:
        with tmp.open("w") as f:
            f.write(text)
            f.flush()
            os.fsync(f.fileno())
        tmp.replace(path)
    except OSError:
        with suppress(OSError):
            tmp.unlink(missing_ok=True)
        raise


def _json(path: Path, default):
    try:
        return json.loads(path.read_text())
    except (OSError, ValueError):
        return default


def _run(cmd, timeout=40, **kw) -> str:
    try:
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, **kw)
        return r.stdout if r.returncode == 0 else ""
    except (OSError, subprocess.TimeoutExpired):
        return ""


_mutex, _held = threading.RLock(), 0


@contextmanager
def locked():
    """One writer at a time over the relay files, across threads and the notifier. Never fetch anything while holding it."""
    global _held
    with _mutex:
        f = None
        if not _held:
            (home() / "relay").mkdir(parents=True, exist_ok=True)
            f = (home() / "relay/lock").open("a")
            fcntl.flock(f, fcntl.LOCK_EX)
        _held += 1
        try:
            yield
        finally:
            _held -= 1
            if f:
                f.close()


def redact(x):
    """The same value, with every text that looks like it holds a secret left out."""
    if isinstance(x, str):
        return "[left out: it looks like a password, token or key]" if SECRET.search(x) else x
    if isinstance(x, dict):
        return {k: redact(v) for k, v in x.items()}
    return [redact(v) for v in x] if isinstance(x, (list, tuple)) else x


def audit(event: str, **data) -> None:
    try:
        data = redact(data)
        f = home() / "relay/bridge.jsonl"
        f.parent.mkdir(parents=True, exist_ok=True)
        with f.open("a") as h:
            h.write(json.dumps({"t": time.strftime("%F %T"), "event": event, **data}, ensure_ascii=False) + "\n")
    except Exception:
        pass  # Logging must never change the outcome of a decision.


# ---- what the worker asks (asks.toml) -------------------------------------

WHERE = ("chat", "github", "server")
WHEN = ("now", "later", "not_ready")
TEXT = ("title", "why", "done", "blocks", "recommend", "reason", "rule", "rule_url", "look", "paste", "sha", "checked_by", "not_ready", "if_silent")
NEEDED = ("title", "why", "done", "recommend", "reason", "rule")


def check_ask(a: dict) -> list[str]:
    """Why this request may not be sent: every message must be readable without opening anything."""
    bad = []
    if type(a.get("id")) is not int:
        return ["id must be a whole number"]
    bad += [f"{k} must be text" for k in TEXT if k in a and not isinstance(a[k], str)]
    bad += [f"{k} is missing" for k in NEEDED if not str(a.get(k) or "").strip()]
    if a.get("where") not in WHERE:
        bad.append("where must be one of " + ", ".join(WHERE))
    if a.get("when") not in WHEN:
        bad.append("when must be one of " + ", ".join(WHEN))
    if a.get("when") == "not_ready" and not a.get("not_ready"):
        bad.append("not_ready must say what the agents still have to do")
    if "pr" in a and type(a["pr"]) is not int:
        bad.append("pr must be a whole number")
    sha = str(a.get("sha", ""))
    if "pr" in a and not re.fullmatch(r"[0-9a-f]{7,40}", sha):
        bad.append("a request about a pull request needs sha, the exact version it is about (7 to 40 characters)")
    opts = a.get("option", [])
    if a.get("where") == "chat" and not (isinstance(opts, list) and 1 <= len(opts) <= 4 and all(
            isinstance(o, dict) and all(isinstance(o.get(k), str) and o[k].strip() for k in ("label", "answer")) for o in opts)):
        bad.append("a chat question needs 1 to 4 [[ask.option]] entries with label and answer, the recommended one first")
    if "comment_on" in a and type(a["comment_on"]) is not int:
        bad.append("comment_on must be a whole number")
    if a.get("where") == "github" and not (a.get("paste") and ("pr" in a or "comment_on" in a)):
        bad.append("a GitHub approval needs paste, the exact comment, and pr or comment_on, where it goes")
    if a.get("where") == "github" and "pr" in a and re.fullmatch(r"[0-9a-f]{7,40}", sha):
        commits = re.findall(r"(?<![0-9a-f])[0-9a-f]{7,40}(?![0-9a-f])", str(a.get("paste", "")).lower())
        if not any(sha.startswith(commit) or commit.startswith(sha) for commit in commits):
            bad.append("paste must name the pull request commit using at least the first 7 characters of sha")
    if a.get("where") == "server" and not (isinstance(a.get("steps"), list) and a["steps"] and all(isinstance(s, str) for s in a["steps"])):
        bad.append("a server task needs steps: a list of plain steps")
    if size(a) > LONGEST:
        bad.append(f"it is too long for one message: at most {LONGEST} characters in all")
    if SECRET.search(json.dumps(a, ensure_ascii=False, default=str)):
        bad.append("it looks like it holds a password, token or key")
    return bad


def _read_asks(text: str) -> tuple[list, list[str]]:
    """The entries, and what cannot be read. When the file as a whole does not parse, each entry is read by itself."""
    try:
        raw = tomllib.loads(text).get("ask", [])
        return (raw, []) if isinstance(raw, list) else ([], ["asks.toml: write each request under [[ask]]"])
    except tomllib.TOMLDecodeError as e:
        whole = e
    found, bad = [], []
    for part in re.split(r"(?m)^(?=[ \t]*\[\[[ \t]*ask[ \t]*\]\])", text)[1:]:
        try:
            found += tomllib.loads(part)["ask"]
        except (tomllib.TOMLDecodeError, KeyError, TypeError) as e:
            m = re.search(r"(?m)^[ \t]*id[ \t]*=[ \t]*(\d+)", part)
            bad.append(f"ask {m.group(1) if m else '?'} cannot be read: {e}")
    return found, bad or [f"asks.toml cannot be read: {whole}"]


# What may change without a new question: how far the request is, not what it asks.
STATE = ("when", "not_ready", "checked_by")


def _key(a: dict) -> str:
    """Names one wording of one request. An answer belongs to it, so a request that asks for something else is asked again."""
    asked = {k: v for k, v in a.items() if k not in STATE}
    return hashlib.sha256(json.dumps(asked, ensure_ascii=False, sort_keys=True, default=str).encode()).hexdigest()[:8]


def load_asks() -> tuple[list[dict], list[str]]:
    try:
        raw, bad = _read_asks((home() / "asks.toml").read_text())
    except FileNotFoundError:
        return [], ["asks.toml does not exist"]
    except (OSError, ValueError) as e:
        return [], [f"asks.toml cannot be read: {e}"]
    good, seen = [], set()
    for a in raw:
        if not isinstance(a, dict):
            bad.append("ask ?: write each request under [[ask]]")
            continue
        why = check_ask(a)
        if type(a.get("id")) is int:
            if a["id"] in seen:
                why.append("the id is used twice")
            seen.add(a["id"])
        if why:
            bad.append(f"ask {a.get('id')}: " + "; ".join(why))
        else:
            good.append({**a, "key": _key(a)})
    return good, bad


class AnswerIndexError(ValueError):
    pass


def answered() -> dict:
    problem = "Cannot read answered.json. Owner decisions are on hold until it is repaired."
    try:
        done = json.loads((home() / "relay/answered.json").read_text())
    except FileNotFoundError:
        return {}
    except (OSError, ValueError):
        raise AnswerIndexError(problem) from None
    fields = {"id": int, "rid": str, "at": (int, float), "title": str, "words": str, "how": str}
    if not isinstance(done, dict) or any(
        not isinstance(rec, dict) or not all(isinstance(rec.get(k), t) for k, t in fields.items())
        or ("pr" in rec and (type(rec["pr"]) is not int or not isinstance(rec.get("sha"), str)))
        for rec in done.values()
    ):
        raise AnswerIndexError(problem)
    return done


def open_asks(every: bool = False, *, cached: bool = False) -> list[dict]:
    """Requests that still wait for the owner, in the worker's order. Those the owner cannot act on yet only with every=True."""
    done = answered()
    asks = [a for a in load_asks()[0] if a["key"] not in done]
    held = {a["key"] for a in asks if blocker(a, cached=cached)}
    ready = [a for a in asks if a["key"] not in held]
    ready.sort(key=lambda a: a["when"] != "now")
    return ready + [a for a in asks if a["key"] in held] if every else ready


def get_ask(number) -> dict | None:
    return next((a for a in load_asks()[0] if a["id"] == int(number)), None)


# ---- GitHub ----------------------------------------------------------------

QUERY = """query($o:String!,$n:String!){repository(owner:$o,name:$n){
 pullRequests(states:OPEN,first:50,orderBy:{field:UPDATED_AT,direction:DESC}){totalCount nodes{number title url isDraft headRefOid mergeStateStatus
  reviewThreads(first:100){pageInfo{hasNextPage} nodes{isResolved}} comments(last:40){nodes{author{login} body url}}
  commits(last:1){nodes{commit{statusCheckRollup{contexts(first:100){pageInfo{hasNextPage} nodes{__typename ... on CheckRun{name status conclusion} ... on StatusContext{context state}}}}}}}}}
 issues(states:OPEN,first:30,orderBy:{field:UPDATED_AT,direction:DESC}){totalCount nodes{number title url labels(first:10){nodes{name}}}}}}"""


def _slim(p: dict) -> dict:
    checks = {"ok": [], "bad": [], "wait": [], "optional_bad": []}
    commits = p["commits"]["nodes"]
    roll = commits[0]["commit"]["statusCheckRollup"] if commits else None
    contexts = roll["contexts"] if roll else {"nodes": [], "pageInfo": {"hasNextPage": False}}
    threads = p["reviewThreads"]
    for c in contexts["nodes"]:
        name = c.get("name") or c.get("context") or "?"
        state = c.get("conclusion") or (c.get("state") if c["__typename"] == "StatusContext" else None)
        kind = "wait" if state in (None, "PENDING", "EXPECTED") else "ok" if state in ("SUCCESS", "NEUTRAL", "SKIPPED") else "bad"
        if kind == "bad" and cfg()["gates"]["optional_check"] in name:
            kind = "optional_bad"
        checks[kind].append(name)
    head = p["headRefOid"]
    bot = cfg()["gates"]["review_bot"]
    trusted = {str(x).lower() for x in cfg()["gates"]["senior_reviewers"] or [owner_login()]}
    clean, seniors = None, 0
    for c in p["comments"]["nodes"]:
        who, body = (c["author"] or {}).get("login", ""), c["body"]
        if who.removesuffix("[bot]") == bot:
            m = re.search(r"Reviewed commit:\W*([0-9a-f]{7,40})", body)
            if m and head.startswith(m.group(1)):
                clean = "find any major issues" in body
        elif who.lower() in trusted and re.search(r"(?m)^\W*VERDICT: MERGE\b", body) and head[:7] in body:
            seniors += 1
    return {"number": p["number"], "title": p["title"], "url": p["url"], "draft": p["isDraft"], "head": head, "merge": p["mergeStateStatus"],
            "threads": sum(not t["isResolved"] for t in threads["nodes"]), "checks": checks, "review_clean": clean, "seniors": seniors,
            "checks_complete": contexts.get("pageInfo", {}).get("hasNextPage") is False,
            "threads_complete": threads.get("pageInfo", {}).get("hasNextPage") is False,
            "comments": [{"by": (c["author"] or {}).get("login", ""), "body": c["body"][:1500], "url": c["url"]} for c in p["comments"]["nodes"]]}


def fetch_github() -> dict | None:
    repo = cfg()["project"]["repo"]
    o, n = repo.split("/")
    raw = _run(["gh", "api", "graphql", "-f", "query=" + QUERY, "-f", "o=" + o, "-f", "n=" + n], 60)
    runs = _run(["gh", "api", f"repos/{repo}/actions/runs?per_page=40"], 60)
    try:
        d = json.loads(raw)["data"]["repository"]
        latest = {}
        for r in json.loads(runs)["workflow_runs"]:
            if r["conclusion"] != "skipped":
                latest.setdefault((r["name"], r["head_branch"]), {"name": r["name"], "branch": r["head_branch"], "url": r["html_url"],
                                                                  "state": r["conclusion"] or r["status"]})
        return {"at": time.time(), "prs": [_slim(p) for p in d["pullRequests"]["nodes"]],
                "issues": [{"number": i["number"], "title": i["title"], "url": i["url"], "labels": [x["name"] for x in i["labels"]["nodes"]]} for i in d["issues"]["nodes"]],
                "issue_count": d["issues"]["totalCount"], "runs": list(latest.values())}
    except (ValueError, KeyError, TypeError):
        return None


def github(max_age: int = 600, *, cached: bool = False) -> dict | None:
    """The last reading, refreshed when older than max_age. An old reading is better than none, and carries its time."""
    f = home() / "relay/github.json"
    old = _json(f, None)
    if cached or dry() or (old and time.time() - old["at"] < max_age):
        return old
    new = fetch_github()
    if new:
        _write(f, json.dumps(new, ensure_ascii=False))
    return new or old


def find_pr(number: int, gh: dict | None = None) -> dict | None:
    return next((p for p in (gh or github() or {"prs": []})["prs"] if p["number"] == number), None)


SHOW, RECORD = 600, 60  # how old, in seconds, a reading of GitHub may be to show a request, and to record an answer
GRACE = 300  # and how much older when GitHub does not answer


def gates(a: dict, max_age: int = SHOW, *, cached: bool = False) -> list[tuple[str, str]]:
    """What was checked before this reached the owner: (state, words), state one of ok, bad, wait, note."""
    out = []
    if "pr" in a:
        gh = github(max_age, cached=cached)
        p = find_pr(a["pr"], gh) if gh else None
        if not gh:
            out.append(("wait", "GitHub did not answer, so nothing below is confirmed"))
        elif time.time() - gh["at"] > max_age + GRACE:
            out.append(("wait", f"GitHub did not answer. The last reading is from {time.strftime('%d %b, %H:%M', time.localtime(gh['at']))}, too old to confirm anything"))
        elif not p:
            out.append(("bad", f"#{a['pr']} is no longer open"))
        else:
            c, head = p["checks"], p["head"][:7]
            if not p["head"].startswith(a["sha"]):
                out.append(("bad", f"The pull request changed since this was written (now {head})"))
            if c["bad"]:
                out.append(("bad", f"Failing checks: {', '.join(c['bad'][:3])}" + (f" and {len(c['bad']) - 3} more" if len(c["bad"]) > 3 else "")))
            elif p.get("checks_complete") is not True:
                out.append(("wait", "GitHub did not confirm the full list of checks"))
            elif c["wait"] or not c["ok"]:
                out.append(("wait", f"Checks still running: {len(c['wait'])}" if c["wait"] else "No checks have run"))
            else:
                out.append(("ok", f"All {len(c['ok'])} automatic checks passed on {head}"))
            if p["threads"]:
                out.append(("bad", f"Review comments still open: {p['threads']}"))
            elif p.get("threads_complete") is not True:
                out.append(("wait", "GitHub did not confirm the full list of review threads"))
            else:
                out.append(("ok", "No open review comments"))
            out.append({True: ("ok", f"The automatic code review found nothing serious on {head}"), False: ("note", f"The automatic code review commented on {head}"),
                        None: ("note", f"No automatic code review of {head} found")}[p["review_clean"]])
            n = cfg()["gates"]["senior_reviews"]
            if p["seniors"] >= n:
                out.append(("ok", f"{p['seniors']} senior reviews say merge"))
            else:
                out.append(("note", f"Senior reviews so far: {p['seniors']} of {n}. Agents still need them to merge"))
    out.append(("ok", f"Recommendation checked by {a['checked_by']}") if a.get("checked_by") else ("note", "Recommendation from the worker, with no second check"))
    return out


def blocker(a: dict, max_age: int = SHOW, *, cached: bool = False) -> str:
    """Why the owner should not act on this yet, or an empty string."""
    if a["when"] == "not_ready":
        return a["not_ready"]
    return next((text for state, text in gates(a, max_age, cached=cached) if state in ("bad", "wait")), "")


def _not_ready(a: dict) -> str:
    """The same, just before an answer is recorded: every way to record one asks this first."""
    why = blocker(a, RECORD)
    return f"This is not ready for you yet, so nothing was recorded. {why}" if why else ""


def approved_on_github(a: dict) -> bool:
    """The exact text is on GitHub under the owner's account. The factory's agents share that account, so this shows it was posted, not by whom."""
    number, login = a.get("pr") or a.get("comment_on"), owner_login().lower()
    want = " ".join(a.get("paste", "").split())
    if not number or not want:
        return False
    raw = _run(["gh", "api", f"repos/{cfg()['project']['repo']}/issues/{number}/comments?per_page=100&sort=created&direction=desc"]) if not dry() else _read(home() / "comments.json")
    try:
        return any(c["user"]["login"].lower() == login and " ".join(c["body"].split()) == want for c in json.loads(raw or "[]"))
    except (ValueError, KeyError, TypeError):
        return False


# ---- the worker ------------------------------------------------------------

def relay() -> dict:
    """The worker's state in plain words."""
    lines = [x for x in _tail(home() / "relay/relay.log").splitlines() if x.strip()]
    last = lines[-1] if lines else ""
    t = last[:16]
    if (home() / "relay/STOP").exists():
        return {"icon": "⏸", "text": "Paused by you. Nothing new starts", "paused": True, "raw": last}
    for rx, icon, say in (
        (r"shift start: (\w+)", "🟢", "Working since {t} on the {1} plan"),
        (r"waiting (\d+) min", "🟢", "Waiting for a job or GitHub, back at {back}"),
        (r"both accounts at their limit until (\S+ \d\d:\d\d)", "🟠", "Both Claude plans are at their limit until {1}"),
        (r"disk under", "🔴", "Stopped: the server's disk is nearly full"),
        (r"only owner items left", "🟠", "Waiting for you: nothing else is left to do"),
        (r"goal reported done", "🏁", "The worker says the goal is finished"),
        (r"4 failed shifts", "🔴", "Four tries failed in a row. The next one is in 2 hours"),
        (r"handing off|shift end|resuming|no RELAY line", "🟢", "Changing shifts"),
    ):
        m = re.search(rx, last)
        if m:
            back = ""
            if "{back}" in say:
                try:
                    back = time.strftime("%H:%M", time.localtime(time.mktime(time.strptime(last[:19], "%Y-%m-%d %H:%M:%S")) + 60 * int(m.group(1))))
                except ValueError:
                    back = "soon"
            return {"icon": icon, "text": say.replace("{t}", t[11:]).replace("{back}", back).replace("{1}", m.group(1) if m.groups() else ""), "paused": False, "raw": last}
    return {"icon": "⚪", "text": "State unknown", "paused": False, "raw": last or "no relay log"}


def worker_activity(n: int = 4) -> list[str]:
    files = sorted((home() / "relay/shifts").glob("*.jsonl"))
    said = []
    if files:
        with files[-1].open(errors="replace") as h:
            for line in h:
                if '"type":"assistant"' not in line:
                    continue
                try:
                    parts = json.loads(line)["message"]["content"]
                except (ValueError, KeyError, TypeError):
                    continue
                said += [p["text"].strip()[:400] for p in parts if p.get("type") == "text" and p["text"].strip()]
    return said[-n:]


def proof() -> list[dict]:
    table = re.search(r"(?m)^\| *Platform *\| *Status *\|.*\n(?:\|.*(?:\n|$))+", _read(home() / cfg()["docs"]["proof"]))
    rows = [[c.strip() for c in x.strip().strip("|").split("|")] for x in table.group(0).splitlines()] if table else []
    out = []
    for r in rows[2:]:
        if len(r) < 3:
            break
        out.append({"name": r[0], "status": r[1], "artifact": r[2]})
    return out[:6]


def disk_gb() -> float:
    return round(shutil.disk_usage(Path.home()).free / 2**30, 1)


def read_doc(name: str) -> dict:
    docs = cfg()["docs"]
    if name not in docs:
        return {"error": f"unknown document; choose one of {', '.join(docs)}"}
    return {"document": name, "text": _read(home() / docs[name], 24_000)}


def pr_detail(number: int) -> dict:
    out = _run(["gh", "pr", "view", str(int(number)), "--repo", cfg()["project"]["repo"], "--json",
                "number,title,state,mergeStateStatus,body,url,additions,deletions,changedFiles"]) if not dry() else ""
    if not out:
        return {"error": "GitHub did not answer, or there is no such pull request"}
    data = json.loads(out)
    data["body"] = data["body"][:6000]
    return data


def think(question: str) -> dict:
    """A stronger model reads the repo and the notes, with no way to change them."""
    if dry():
        return {"answer": redact(_read(home() / "think.txt")) or "no answer"}
    cmd = cfg()["worker"]["think"]
    if not cmd:
        return {"error": "no stronger model is set up"}
    prompt = ("Read-only advice for the owner of this project. Do not change anything. Read what you need in this repo and in "
              f"{home()} (its Markdown files). Never open secrets files. Answer in at most 180 words: the answer, "
              f"the main trade-off, one recommendation. Say what you could not confirm.\n\nQuestion: {question[:3000]}")
    env = {k: os.environ[k] for k in ("PATH", "HOME", "CLAUDE_CONFIG_DIR", "CODEX_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME") if k in os.environ}
    out = redact(_run(cmd, 330, input=prompt, cwd=Path(cfg()["project"]["checkout"]).expanduser(), env=env))
    return {"answer": out.strip()[-5000:]} if out.strip() else {"error": "the stronger model did not answer; say so"}


# ---- Telegram --------------------------------------------------------------

def api(method: str, **payload) -> dict:
    """Call Telegram as this profile's bot, outside the model."""
    if dry():
        with (home() / "outbox.jsonl").open("a") as h:
            h.write(json.dumps({"method": method, **payload}, ensure_ascii=False) + "\n")
        return {"ok": True, "result": {"message_id": payload.get("message_id") or (home() / "outbox.jsonl").read_text().count("\n")}}
    env = _read(Path(__file__).resolve().parents[2] / ".env")
    m = re.search(r"(?m)^TELEGRAM_BOT_TOKEN=['\"]?([^'\"\s]+)", env)
    if not m:
        return {}
    req = urllib.request.Request(f"https://api.telegram.org/bot{m.group(1)}/{method}",
                                 json.dumps(payload).encode(), {"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=20) as r:
            return json.load(r)
    except Exception as e:  # never let the URL, which holds the token, reach a log
        try:
            why = str(json.loads(e.read())["description"])[:200]  # Telegram's own words, which never hold the token
        except Exception:
            why = ""
        if "not modified" not in why:
            audit("telegram_failed", method=method, error=type(e).__name__, code=getattr(e, "code", None), why=why)
        return {"ok": False, "why": why}


def _plain(html: str) -> str:
    return re.sub(r"<[^>]+>", "", html).replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")


def send(card: tuple[str, list], message_id: int | None = None, same_subject: bool = False) -> int:
    """Send a card (HTML, button rows) to the owner, or change one already sent. Returns the message id, or 0.

    After it, a bare "yes" is no longer about the request shown before, unless same_subject says so."""
    html, buttons = card
    base = {"chat_id": owner(), "link_preview_options": {"is_disabled": True}, "reply_markup": {"inline_keyboard": buttons}}
    method = "editMessageText" if message_id else "sendMessage"
    if message_id:
        base["message_id"] = message_id
    r = api(method, text=html, parse_mode="HTML", **base)
    if not r.get("ok") and message_id:
        if "not modified" in r.get("why", ""):
            return message_id
        base.pop("message_id")  # too old to change, or gone: send it as a new message
        method, message_id = "sendMessage", None
        r = api(method, text=html, parse_mode="HTML", **base)
    if not r.get("ok"):
        r = api(method, text=_plain(html)[:4000], **base)
    got = int((r.get("result") or {}).get("message_id") or 0) if r.get("ok") else 0
    if got and not same_subject:
        saw([], 0)
    if got and not message_id:
        with (home() / "relay/sent.jsonl").open("a") as h:
            h.write(json.dumps({"t": time.strftime("%FT%TZ", time.gmtime()), "text": _plain(html)}, ensure_ascii=False) + "\n")
    return got


# ---- decisions -------------------------------------------------------------

def _entry(title: str, body: str) -> None:
    f = home() / cfg()["docs"]["answers"]
    entry = f"## {time.strftime('%F %H:%M')} {title}\n\n{body}\n\n"
    with locked():
        old = f.read_text() if f.exists() else "# Answers from the owner\n"
        i = old.find("\n## ")
        _write(f, old[: i + 1] + entry + old[i + 1:] if i >= 0 else old.rstrip() + "\n\n" + entry)
        try:
            (home() / "relay/WAKE").touch()
        except OSError as e:
            audit("wake_failed", error=type(e).__name__)


def _already_in_answers(key: str, body: str) -> bool:
    """That exact entry is the newest one for the key in answers.md."""
    f = home() / cfg()["docs"]["answers"]
    try:
        entries = f.read_text().split("\n## ")[1:]
    except OSError:
        return False
    newest = next((e for e in entries if f"Request key: `{key}`." in e), "")
    return body.strip() in newest


def _request_version(key: str, rec: dict) -> str:
    version = f"Request key: `{key}`."
    if "pr" in rec:
        version += f" Pull request #{rec['pr']}, commit `{rec['sha']}`."
    return version


def _request_changed(a: dict) -> str:
    current = get_ask(a["id"])
    if not current or current["key"] != a["key"]:
        return "This request changed since. Open it again to see the new one."
    if current["when"] == "not_ready":
        return f"This is not ready for you yet, so nothing was recorded. {current['not_ready']}"
    return ""


def record_answer(a: dict, words: str, how: str) -> dict:
    """Record the owner's answer word for word. Returns the record, or {"error"}."""
    words = words.strip()
    if not words:
        return {"error": "the answer is empty"}
    if SECRET.search(words):
        return {"error": "This looks like a password, token or key. It was not recorded. Set it on the server instead."}
    late = {"error": f"Item {a['id']} already has your answer."}
    if a["key"] in answered():
        return late
    why = _not_ready(a)
    if why:
        return {"error": why}
    rec = {"id": a["id"], "rid": secrets.token_hex(4), "at": time.time(), "title": a["title"], "words": words[:3000], "how": how}
    rec.update({k: a[k] for k in ("pr", "sha") if k in a})
    options = "".join(f"\n- {o['label']}: {o['answer']}" + (" (recommended)" if i == 0 else "") for i, o in enumerate(a.get("option", [])))
    with locked():
        why = _request_changed(a)
        if why:
            return {"error": why}
        done = answered()
        if a["key"] in done:
            return late
        body = f"{_request_version(a['key'], rec)}\n\n{rec['words']}\n\n({how}. This is not an approval on GitHub.)" + (f"\n\nWhat was asked: {a['why']}\nOptions shown:{options}" if options else "")
        if not _already_in_answers(a["key"], body):
            _entry(f"answer to item {a['id']}: {a['title']}", body)
        done[a["key"]] = rec
        _write(home() / "relay/answered.json", json.dumps(done, ensure_ascii=False))
    audit("answer", item=a["id"], how=how, words=rec["words"])
    return rec


def undo(rid: str) -> dict:
    """Take an answer back. The record keeps both lines, so a worker that already read the first one sees the change."""
    with locked():
        done = answered()
        key = next((k for k, r in done.items() if r["rid"] == rid), None)
        if not key:
            return {"error": "That answer was already taken back."}
        rec = done.pop(key)
        _entry(f"undo: ignore the answer to item {rec['id']} given at {time.strftime('%H:%M', time.localtime(rec['at']))}",
               f"{_request_version(key, rec)}\n\nThe owner took back \"{rec['words'][:300]}\". Stop any work that relied on it. The item is open again.")
        _write(home() / "relay/answered.json", json.dumps(done, ensure_ascii=False))
    audit("undo", item=rec["id"])
    return rec


def mark_posted(a: dict) -> str:
    """The owner says the GitHub comment is posted: check it, then wake the worker. Returns what is wrong, or an empty string."""
    why = _not_ready(a)
    if why:
        return why
    if not approved_on_github(a):
        return "I cannot find that comment on GitHub yet. Paste it exactly as shown, then tap again."
    with locked():
        why = _request_changed(a)
        if why:
            return why
        done = answered()
        done[a["key"]] = {"id": a["id"], "rid": secrets.token_hex(4), "at": time.time(), "title": a["title"], "words": a["paste"], "how": "Posted on GitHub", **{k: a[k] for k in ("pr", "sha") if k in a}}
        _write(home() / "relay/answered.json", json.dumps(done, ensure_ascii=False))
        (home() / "relay/WAKE").touch()
    audit("posted", item=a["id"])
    return ""


def set_paused(on: bool) -> str:
    stop = home() / "relay/STOP"
    if on:
        stop.touch()
        audit("pause")
        return "Paused. The current shift finishes, then nothing new starts."
    if stop.exists():
        stop.replace(home() / "relay/STOP.used")
    start = cfg()["worker"]["start"]
    if start and not dry():
        _run([str(Path(start).expanduser())], 40, stdin=subprocess.DEVNULL)
    audit("resume")
    return "Running again."


# An answer is clear when nothing in it asks, doubts or takes back. Anything else is shown for one tap.
UNSURE = re.compile(r"\?|\b(maybe|perhaps|not sure|don'?t know|think about|thinking|hmm+|wait|unless|depends|but|except|if|sounds|expensive|talvez|acho|não sei|nao sei|depende|mas|se|espera|será|caro)\b", re.I)


# Words that ask for more, put it off or are only polite. They decide nothing, whatever the model makes of them.
ASKS_MORE = re.compile(
    r"\b(tell me|show me|explain|describe|remind|more (about|info\w*|details?)|details?|why|how|which|who|when|where|later|tomorrow|not (now|yet)|skip|hello|hi|hey|hold on|one sec\w*|a sec|let me (see|check)|think|sleep on|dunno|need (more )?time|more time|no idea|don'?t (understand|get it)|not (today|sure)"
    r"|what(?! you (recommend|suggest|propose|sa(id|y)))"
    r"|me (diz|diga|fala|fale|conta|conte|mostra|mostre|explica|explique|lembra|lembre)|expli(ca|que)\w*|mostr[ae]\w*|mais (sobre|info\w*|detalhes?)|detalhes?|por ?qu[eê]|qual|quais|quando|quem|onde"
    r"|depois|amanhã|agora não|agora nao|ainda não|ainda nao|hoje não|hoje nao|não hoje|nao hoje|oi|olá|pensar|vou ver|pera[íi]?|deixa eu|(não|nao) (entendi|faço ideia|faco ideia|sei)"
    r"|(o que|como)(?! (você|voce|vc) (recomend|suger|prop|disse|falou)))\b"
    r"|^\W*(thanks?|thank you|obrigad[oa]|valeu)\b", re.I)


def is_clear(words: str) -> bool:
    words = re.sub("[’ʼ‘`´]", "'", words or "")
    return bool(words) and not UNSURE.search(words) and not ASKS_MORE.search(words) and len(words) <= 400


def picks(words: str, a: dict) -> bool:
    """The words are exactly one option of this request, with or without its number or a yes in front."""
    if "?" in words:
        return False
    plain = lambda x: " ".join(re.findall(r"\w+", x.lower()))
    said = re.sub(r"^(item |number |n[úu]mero )?(\d+|" + "|".join(NUMBER_WORDS) + r") ", "", plain(words))
    said = {said, re.sub(r"^(yes|sim) ", "", said)}
    return any(said & {plain(o["label"]), plain(o["answer"])} for o in a.get("option", []))


NUMBER_WORDS = {w: i for i, w in enumerate("zero one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen twenty".split())}
NUMBER_WORDS |= {w: i for i, w in enumerate("zero um dois três quatro cinco seis sete oito nove dez onze doze treze quatorze quinze dezesseis dezessete dezoito dezenove vinte".split())} | {"duas": 2, "tres": 3, "catorze": 14}
ARTICLES = ("one", "um")  # "the free one" names no item


def _digits(words: str) -> str:
    return re.sub(r"[^\W\d_]+", lambda m: str(NUMBER_WORDS.get(m.group(0), m.group(0))), words.lower())


def names_item(words: str, number: int) -> bool:
    return bool(re.search(rf"(?:\bitems?|\bnumber|\bn[úu]mero|#|^)\s*{int(number)}\b", _digits(words)))


def names_another(words: str, number: int) -> bool:
    """The words hold the number of another request, or "item" with any other number."""
    plain = re.sub(rf"\b({'|'.join(ARTICLES)})\b", "", words.lower())
    others = {a["id"] for a in load_asks()[0]} - {number}
    return (any(int(n) != number for n in re.findall(r"(?:\bitems?|\bnumber|\bn[úu]mero|#)\s*(\d+)\b", _digits(words)))
            or any(int(n) in others for n in re.findall(r"\b(\d+)\b", _digits(plain))))


YES = set("yes yeah yep ok okay sure right correct exactly please do it that this is go ahead record confirm sim isso certo exato pode gravar grava por favor claro".split())


def only_yes(words: str) -> bool:
    """The words agree, and do not say to what. The number of an item does not count."""
    return set(re.findall(r"[^\W\d_]+", re.sub(r"\b(items?|number|n[úu]mero)\s+\w+", "", words.lower()))) <= YES


def on_screen() -> dict:
    """What the owner has seen: the last card (id, at), for each request the wording they saw last (seen), and when that last changed (changed)."""
    return _json(home() / "relay/current.json", {})


def current_ask(seen: dict | None = None) -> int | None:
    """The request whose card the owner saw last, for an hour."""
    c = on_screen() if seen is None else seen
    return c.get("id") if time.time() - c.get("at", 0) < 3600 else None


def saw(asks: list[dict], card: int, *, turn: str = "") -> None:
    """These requests, in this wording, went to the owner's screen. card is the one on it now, 0 for a list or another page.

    card_at is when the last card came. It covers an older proposal, whatever comes after it."""
    with locked():
        c = on_screen()
        old, new = c.get("seen", {}), {str(a["id"]): a["key"] for a in asks}
        c["seen"] = {**old, **new} if card else {**new, **old}  # a list shows too little to stand for a new wording
        now = time.time()
        c.update(id=card, at=now, changed=now, talked=False, turn=turn)
        if card:
            c["card_at"] = now
        _write(home() / "relay/current.json", json.dumps(c))


def talked(turn: str) -> None:
    """The model has replied since the card in this reading, so a bare yes may be to that reply."""
    with locked():
        c = on_screen()
        if c and not (turn and c.get("turn") == turn):
            _write(home() / "relay/current.json", json.dumps({**c, "talked": True}))


# One proposal at a time: a new order for the worker, or an answer that could be read two ways.

def _pending() -> Path:
    return home() / "relay/pending.json"


def pending() -> dict | None:
    """The proposal on the owner's screen. One whose card never went out is not there to confirm."""
    p = _json(_pending(), None)
    return p if p and p.get("message_id") and time.time() - p["at"] < PENDING_TTL else None


def propose(kind: str, text: str, a: dict | None = None) -> dict:
    text = (text or "").strip()
    if kind not in ("answer", "instruction"):
        return {"error": "kind must be answer or instruction"}
    if not text:
        return {"error": "text is empty: write the owner's decision in full"}
    if SECRET.search(text):
        return {"error": "This looks like a password, token or key. Do not record it. Tell the owner to set it on the server."}
    if size(text) > LONGEST:
        return {"error": f"This is too long to show in one message (at most {LONGEST} characters). Nothing is waiting. Shorten it, or split it in two."}
    p = {"id": secrets.token_hex(4), "at": time.time(), "kind": kind, "text": text, "ask": a["id"] if a else None,
         "key": a["key"] if a else None, "title": a["title"] if a else None, **{k: a[k] for k in ("pr", "sha") if a and k in a}}
    with locked():
        old = pending()
        _write(_pending(), json.dumps(p, ensure_ascii=False))
    if old:
        p["replaced"] = old.get("message_id")
    audit("propose", kind=kind, text=p["text"], item=p["ask"])
    return p


def set_message(pid: str, message_id: int) -> None:
    """The proposal's card is on the owner's screen, or did not go out (0) and the proposal is dropped."""
    with locked():
        p = _json(_pending(), None)
        if p and p["id"] == pid:
            if message_id:
                _write(_pending(), json.dumps({**p, "message_id": message_id, "shown": time.time()}, ensure_ascii=False))
            else:
                _pending().unlink(missing_ok=True)


GONE = "That one is no longer waiting. Nothing was changed."


def settle(pid: str | None, yes: bool) -> dict:
    """Confirm or drop the waiting proposal. It is taken first, so that two taps cannot record it twice."""
    claimed = home() / f"relay/pending.{secrets.token_hex(4)}.json"
    with locked():
        p = pending()
        if not p or (pid is not None and p["id"] != pid):
            return {"error": GONE}
        _pending().replace(claimed)
    if not yes:
        claimed.replace(home() / "relay/pending.cancelled.json")
        audit("cancel")
        return {**p, "result": "Cancelled. Nothing was recorded."}
    try:
        if p["kind"] == "answer":
            a = next((x for x in load_asks()[0] if x["key"] == p["key"]), None)
            rec = record_answer(a, p["text"], "A summary the owner confirmed") if a else {"error": "That question changed since. Nothing was recorded."}
            if "error" in rec:
                claimed.replace(home() / "relay/pending.cancelled.json")
                return rec
            p["rid"] = rec["rid"]
        else:
            _entry("instruction", p["text"] + "\n\n(Confirmed by the owner. This is not an approval on GitHub.)")
    except (OSError, AnswerIndexError):
        with locked():
            if not _pending().exists():  # a newer proposal stays
                claimed.replace(_pending())
        raise
    if p["kind"] == "instruction":
        audit("confirm", kind=p["kind"])
    claimed.replace(home() / "relay/pending.done.json")
    return {**p, "result": "Recorded. The worker reads it at its next shift."}
