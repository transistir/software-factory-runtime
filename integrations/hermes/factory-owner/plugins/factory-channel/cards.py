"""Every message the owner sees, built from facts by code. Each function returns (HTML, button rows)."""
from __future__ import annotations

import html
import re
import time

try:
    from . import core
except ImportError:
    import core

ICON = {"ok": "✅", "bad": "❌", "wait": "⏳", "note": "▫️"}


def esc(s) -> str:
    return html.escape(str(s), quote=False)


def link(url: str, text: str) -> str:
    return f'<a href="{html.escape(url)}">{esc(text)}</a>'


def rich(s: str) -> str:
    """Plain text from the worker, with its links, bold, code and #123 made clickable."""
    out, pos = [], 0
    for m in re.finditer(r"\[([^\]]+)\]\((https?://[^)\s]+)\)|\*\*(.+?)\*\*|`([^`]+)`|(?<![\w/#])#(\d+)\b|(https?://[^\s)]+[^\s).,])", s or ""):
        out.append(esc(s[pos:m.start()]))
        name, url, bold, code, num, bare = m.groups()
        out.append(link(url, name) if url else f"<b>{esc(bold)}</b>" if bold else f"<code>{esc(code)}</code>" if code
                   else link(f"{core.repo_url()}/issues/{num}", "#" + num) if num else link(bare, re.sub(r"^https?://(www\.)?", "", bare)[:40]))
        pos = m.end()
    return "".join(out) + esc((s or "")[pos:])


def btn(text: str, data: str) -> dict:
    return {"text": text[:60], "callback_data": "f:" + data}


def url_btn(text: str, url: str) -> dict:
    return {"text": text, "url": url}


def fit(lines: list[str], limit: int = 3900) -> str:
    """Whole lines only, so that a tag is never cut in half."""
    out, size = [], 0
    for x in lines:
        if size + len(x) + 1 > limit:
            out.append("…")
            break
        out.append(x)
        size += len(x) + 1
    return "\n".join(out)


NOT_READY = "Not ready, nothing for you to do yet:"
TOO_LONG = "This request is too long to show in full, so nothing can be decided here. The worker has to shorten it."


def whole(text: str) -> bool:
    return not text.endswith("\n…") and TOO_LONG not in text


NAV = lambda: [btn("🏠 Overview", "overview"), btn("🙋 Needs you", "needs")]


# ---- moving between pages inside one message ---------------------------------

def _nav() -> dict:
    return core._json(core.home() / "relay/nav.json", {})


def page(name: str) -> tuple[str, list]:
    if name.startswith("item:"):
        a = core.get_ask(name[5:])
        if not a:
            return f"There is no open item {esc(name[5:])}. It may be settled.", [NAV()]
        return item(a)
    return {"overview": overview, "needs": needs, "prs": prs, "proof": proof, "issues": issues, "actions": actions, "help": help_card}[name]()


def here(mid: int) -> str | None:
    """The page a message shows now, or None when it is not a page."""
    trail = _nav().get(str(mid))
    return trail[-1] if trail else None


def show(name: str, mid: int | None = None, trail: list | None = None, *, turn: str = "") -> int:
    """Show a page as a new message, or in place of message mid. trail holds the pages before it, for Back."""
    trail = [x for x in trail or []]
    a = core.get_ask(name[5:]) if name.startswith("item:") else None
    listed = core.open_asks() if name == "needs" else []  # read before the page, so that a later wording never counts as seen
    text, keys = item(a) if a else page(name)
    if name != "overview" or trail:
        keys = keys + [[btn("⬅️ Back", "back")]]
    got = core.send((text, keys), mid, same_subject=True)  # saw() below says what is on the screen now
    if got:
        if a:
            core.saw([a] if whole(text) and NOT_READY not in text else [], a["id"], turn=turn)
        else:
            core.saw([x for x in listed if "pr" not in x and in_list(x) in text and whole(item(x)[0])], 0, turn=turn)  # the list names no commit
        with core.locked():
            nav = {k: v for k, v in _nav().items() if k != str(got)}
            nav[str(got)] = (trail + [name])[-20:]
            core._write(core.home() / "relay/nav.json", core.json.dumps(dict(list(nav.items())[-60:])))
    return got


def go(name: str, mid: int, came_from: str | None = None) -> int:
    trail = _nav().get(str(mid)) or ([came_from] if came_from else [])
    return show(name, mid, trail[:-1] if trail and trail[-1] == name else trail)


def back(mid: int) -> int:
    trail = _nav().get(str(mid)) or []
    if len(trail) > 1:
        return show(trail[-2], mid, trail[:-2])
    return show("needs" if not trail or trail[0].startswith("item:") else "overview", mid)


def _age(gh: dict | None) -> str:
    return "GitHub did not answer" if not gh else "GitHub read at " + time.strftime("%H:%M", time.localtime(gh["at"]))


def groups(gh: dict | None) -> dict[str, list[dict]]:
    """Each open pull request in exactly one place, by who has to act."""
    mine = {a["pr"] for a in core.open_asks() if "pr" in a}
    g = {"you": [], "fix": [], "run": [], "incomplete": [], "review": [], "draft": []}
    for p in (gh or {"prs": []})["prs"]:
        c = p["checks"]
        g["you" if p["number"] in mine else "draft" if p["draft"] else "fix" if c["bad"] or p["threads"] or p["merge"] == "DIRTY"
          else "incomplete" if p.get("checks_complete") is not True or p.get("threads_complete") is not True
          else "run" if c["wait"] else "review"].append(p)
    return g


def how(a: dict) -> str:
    return {"chat": "one tap", "github": "a comment on GitHub", "server": "a few steps on your computer"}[a["where"]]


def overview() -> tuple[str, list]:
    gh, r, asks = core.github(), core.relay(), core.open_asks()
    base, p = core.repo_url(), core.cfg()["project"]
    lines = [f"<b>{esc(p['name'])}</b> · {time.strftime('%a %d %b, %H:%M')}", f"{r['icon']} {esc(r['text'])}"]
    free = core.disk_gb()
    if free < 3:
        lines.append(f"⚠️ Server disk: {free} GB free. Work stops below 2 GB")
    rows = core.proof()
    if rows:
        lines += ["", f"<b>Goal</b>: {esc(p['goal'])}" if p["goal"] else "<b>Goal</b>"]
        for x in rows:
            done = x["status"].lower().startswith("proven")
            lines.append(f"{'✅' if done else '🔨'} {esc(x['name'])}: {esc(x['status'])}" + (f" · {rich(x['artifact'])}" if x["artifact"] else ""))
    lines += ["", f"<b>Needs you: {len(asks)}</b>" if asks else "<b>Nothing needs you</b> 🎉"]
    for a in asks[:3]:
        lines.append(f"{a['id']}. {rich(a['title'])} <i>({how(a)})</i>")
    if len(asks) > 3:
        lines.append(f"… and {len(asks) - 3} more")
    g = groups(gh)
    total = sum(map(len, g.values()))
    lines += ["", f"<b>{link(base + '/pulls', f'Pull requests: {total}')}</b>"]
    for key, name in (("you", "🙋 Waiting for you"), ("fix", "🔧 Agents fixing"), ("run", "⏳ Checks running"), ("incomplete", "⏳ GitHub reading incomplete"), ("review", "👀 Checks passed, agents review next"), ("draft", "✏️ Draft")):
        if g[key]:
            lines.append(f"{name}: " + " ".join(link(x["url"], f"#{x['number']}") for x in g[key]))
    bad = [x for x in (gh or {"runs": []})["runs"] if x["state"] not in ("success", "neutral", "cancelled", "skipped")]
    lines += ["", f"<b>{link(base + '/actions', 'Actions')}</b>: " + ("all recent runs passed" if not bad else f"{len(bad)} running or failed")]
    for x in bad[:3]:
        lines.append(f"{'❌' if x['state'] in ('failure', 'timed_out', 'startup_failure') else '⏳'} {link(x['url'], x['name'])} on {esc(x['branch'])}")
    lines.append(f"<b>{link(base + '/issues', 'Issues')}</b>: {gh['issue_count'] if gh else '?'} open")
    lines += ["", f"<i>{_age(gh)}</i>"]
    keys = [[btn(f"▶️ Answer {len(asks)}, one at a time" if len(asks) > 1 else "▶️ Answer it", "next:0")]] if asks else []
    keys += [[btn("🙋 Needs you", "needs"), btn("🔀 Pull requests", "prs")],
             [btn("▶️ Resume", "resume") if r["paused"] else btn("⏸ Pause", "pause"), btn("🔄 Refresh", "refresh")]]
    return fit(lines), keys


def in_list(a: dict) -> str:
    return f"{a['id']}. {rich(a['title'])}\n     👉 {rich(a['recommend'])} <i>({how(a)})</i>"


def needs() -> tuple[str, list]:
    every = core.open_asks(every=True)
    asks = [a for a in every if not core.blocker(a)]
    held = [a for a in every if core.blocker(a)]
    lines = [f"<b>Needs you: {len(asks)}</b>" if asks else "<b>Nothing needs you right now</b> 🎉"]
    for when, head in (("now", "Now, this holds up work"), ("later", "When you have time")):
        part = [a for a in asks if a["when"] == when]
        if part:
            lines += ["", f"<b>{head}</b>"]
            lines += [in_list(a) for a in part]
    if held:
        lines += ["", "<b>Not ready, nothing for you to do yet</b>"]
        lines += [f"{a['id']}. {rich(a['title'])}: {rich(core.blocker(a))}" for a in held]
    nums = [btn(str(a["id"]), f"item:{a['id']}") for a in asks]
    keys = [[btn("▶️ One at a time", "next:0")]] if asks else []
    keys += [nums[i:i + 5] for i in range(0, len(nums), 5)]
    return fit(lines), keys + [[btn("🏠 Overview", "overview")]]


def item(a: dict) -> tuple[str, list]:
    """One request: what it is, why now, what was already done and checked, the recommendation, and the buttons that settle it."""
    done = core.answered().get(a["key"])
    if done:
        return answered(done)
    block = core.blocker(a)
    lines = [f"<b>{a['id']}. {rich(a['title'])}</b>", "", rich(a["why"])]
    if a.get("blocks"):
        lines.append(f"<b>Holds up:</b> {rich(a['blocks'])}")
    lines += [f"<b>Already done:</b> {rich(a['done'])}", "", "<b>Checked just before this message</b>"]
    lines += [f"{ICON[state]} {esc(text)}" for state, text in core.gates(a)]
    rule = a.get("rule_url") or core.cfg()["gates"]["rules_url"]
    lines.append(f"📏 <b>Why it is yours:</b> {rich(a['rule'])}" + (f" ({link(rule, 'the rule')})" if rule else ""))
    nav = [btn("⏭ Next", f"next:{a['id']}"), btn("🙋 All", "needs")]
    see = [url_btn("👁 Look first", a["look"])] if a.get("look") else []
    if block:
        lines += ["", f"✋ <b>{NOT_READY}</b> {rich(block)}"]
        return fit(lines), [x for x in (see, nav) if x]
    lines += ["", f"👉 <b>Recommended: {rich(a['recommend'])}</b>", rich(a["reason"])]
    keys = []
    if a["where"] == "chat":
        opts = a["option"]
        lines += [""] + [f"{'⭐' if i == 0 else '•'} <b>{esc(o['label'])}</b>: {rich(o['answer'])}" for i, o in enumerate(opts)]
        lines += ["", "<i>Tap one, or answer in your own words by text or voice.</i>"]
        keys = ([see] if see else []) + [[btn(("⭐ " if i == 0 else "") + o["label"], f"opt:{a['id']}:{a['key']}:{i}")] for i, o in enumerate(opts)]
    elif a["where"] == "github":
        page = f"{core.repo_url()}/issues/{a.get('pr') or a['comment_on']}#issue-comment-box"
        lines += ["", "<b>To agree, two taps:</b> copy the text, then paste it as a comment on GitHub.", f"<pre>{esc(a['paste'])}</pre>"]
        copy = [{"text": "📋 Copy", "copy_text": {"text": a["paste"]}}] if len(a["paste"]) <= 256 else []
        keys = ([see] if see else []) + [copy + [url_btn("💬 Open GitHub", page)],
                                        [btn("✔️ I posted it", f"posted:{a['id']}:{a['key']}")]]
    else:
        lines += ["", "<b>Steps</b>"] + [f"{i}. {rich(s)}" for i, s in enumerate(a["steps"], 1)]
    if a.get("if_silent"):
        lines.append(f"<i>If you do not answer: {rich(a['if_silent'])}</i>")
    text = fit(lines)
    if not whole(text):
        return f"<b>{a['id']}. {esc(a['title'][:200])}</b>\n\n✋ {TOO_LONG}", [nav]
    return text, keys + [nav]


def after(number: int) -> dict | None:
    """The next request to answer after this one, round the list once."""
    asks = core.open_asks()
    ids = [a["id"] for a in asks]
    i = ids.index(number) + 1 if number in ids else 0
    return asks[i % len(asks)] if asks else None


def version(x: dict) -> list[str]:
    """The exact version an answer is for, when it is about a pull request."""
    return [f"<i>Pull request {link(core.repo_url() + '/pull/' + str(x['pr']), '#' + str(x['pr']))}, commit <code>{esc(x['sha'][:8])}</code></i>", ""] if "pr" in x else []


def answered(rec: dict) -> tuple[str, list]:
    left = len(core.open_asks())
    more = [btn(f"⏭ Next ({left} left)", f"next:{rec['id']}")] if left else [btn("🏠 Overview", "overview")]
    undo = [btn("↩️ Undo", f"undo:{rec['rid']}")] if rec["how"] != "Posted on GitHub" else []
    where = "Found on GitHub. The worker carries on from there." if rec["how"] == "Posted on GitHub" else "The worker reads it at its next shift, or right away if it was waiting."
    return fit([f"✅ <b>Recorded: {rec['id']}. {rich(rec['title'])}</b>", "", f"“{esc(rec['words'])}”", "", *version(rec), f"<i>{where}</i>"]), [undo + more]


def proposal(p: dict) -> tuple[str, list]:
    head = f"Your answer to {p['ask']}. {esc(p['title'][:60])}" if p["kind"] == "answer" else "New order for the worker"
    return (fit([f"<b>{head}</b>", "", *version(p), esc(p["text"]), "", "<i>Did I get that right? Tap, or say “confirm” or “cancel”.</i>"]),
            [[btn("✅ Yes, record it", f"y:{p['id']}"), btn("✖️ Cancel", f"n:{p['id']}")]])


def settled(p: dict) -> tuple[str, list]:
    keys = [[btn("↩️ Undo", f"undo:{p['rid']}"), btn("⏭ Next", f"next:{p['ask']}")]] if p.get("rid") else [NAV()]
    return fit([f"{'✖️' if 'Cancel' in p['result'] else '✅'} <b>{esc(p['result'])}</b>", "", *version(p), esc(p["text"])]), keys


def prs() -> tuple[str, list]:
    gh = core.github()
    g = groups(gh)
    lines = [f"<b>{link(core.repo_url() + '/pulls', 'Pull requests')}</b>"]
    for key, name in (("you", "🙋 Waiting for you"), ("fix", "🔧 Agents fixing"), ("run", "⏳ Checks running"), ("incomplete", "⏳ GitHub reading incomplete"), ("review", "👀 Checks passed, agents review next"), ("draft", "✏️ Draft")):
        if not g[key]:
            continue
        lines += ["", f"<b>{name}</b>"]
        for p in g[key]:
            why = [f"failing checks: {len(p['checks']['bad'])}" if p["checks"]["bad"] else "", f"open comments: {p['threads']}" if p["threads"] else "", "conflicts with main" if p["merge"] == "DIRTY" else ""]
            why = ", ".join(x for x in why if x)
            lines.append(f"{link(p['url'], '#' + str(p['number']))} {esc(p['title'][:90])}" + (f" <i>({why})</i>" if why else ""))
    if len(lines) == 1:
        lines.append("None open." if gh else "GitHub did not answer.")
    return fit(lines + ["", f"<i>{_age(gh)}</i>"]), [NAV()]


def proof() -> tuple[str, list]:
    rows = core.proof()
    lines = [f"<b>Goal</b>: {esc(core.cfg()['project']['goal'])}", ""]
    for x in rows:
        lines += [f"{'✅' if x['status'].lower().startswith('proven') else '🔨'} <b>{esc(x['name'])}</b>: {esc(x['status'])}", f"     {rich(x['artifact']) or 'No proof yet'}"]
    lines += ["", "<i>Proven means a link to a real run, not a passing build.</i>"]
    return fit(lines if rows else ["No proof table yet."]), [NAV()]


def issues() -> tuple[str, list]:
    gh = core.github()
    lines = [f"<b>{link(core.repo_url() + '/issues', 'Open issues')}: {gh['issue_count'] if gh else '?'}</b>", ""]
    for i in (gh or {"issues": []})["issues"][:15]:
        lines.append(f"{link(i['url'], '#' + str(i['number']))} {esc(i['title'][:90])}" + (" 🙋" if "needs-owner" in i["labels"] else ""))
    return fit(lines + ["", f"<i>{_age(gh)}</i>"]), [NAV()]


def actions() -> tuple[str, list]:
    gh = core.github()
    mark = {"success": "✅", "failure": "❌", "timed_out": "❌", "startup_failure": "❌", "cancelled": "▫️", "neutral": "▫️"}
    lines = [f"<b>{link(core.repo_url() + '/actions', 'Latest runs')}</b>", ""]
    for r in (gh or {"runs": []})["runs"][:12]:
        lines.append(f"{mark.get(r['state'], '⏳')} {link(r['url'], r['name'])} on {esc(r['branch'])}")
    return fit(lines + ["", f"<i>{_age(gh)}</i>"]), [NAV()]


def paused(text: str) -> tuple[str, list]:
    on = core.relay()["paused"]
    return f"{'⏸' if on else '🟢'} <b>{esc(text)}</b>", [[btn("▶️ Resume", "resume") if on else btn("⏸ Pause", "pause"), btn("🏠 Overview", "overview")]]


def help_card() -> tuple[str, list]:
    return ("<b>Tap, type or say it</b>\n\n"
            "<b>overview</b>: what is happening, with links\n<b>needs</b>: what waits for you\n<b>next</b>: one decision at a time\n"
            "<b>item 10</b>: one decision in full\n<b>prs</b>, <b>issues</b>, <b>actions</b>: GitHub\n<b>proof</b>: how far the goal is\n<b>pause</b>, <b>resume</b>: the work\n\n"
            "Anything else, ask in your own words, in English or Portuguese.\n"
            "I record your decisions word for word. I cannot approve, merge or run anything."), [NAV()]
