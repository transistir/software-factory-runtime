"""Hermes plugin: the factory's human channel. Code answers commands and records decisions; the model only explains."""
from __future__ import annotations

import asyncio
import json
import re
import threading
import time
from uuid import uuid4

from . import cards, commands, core

ALLOWED = {"project_status", "project_asks", "project_read", "project_pr", "project_answer", "project_order", "project_think", "skill_view", "skills_list"}
ABOVE = "⬆️ There it is. Tap a button, or ask me about any line."  # Hermes needs some text to close a spoken turn
FORWARD_NOTICE = "I do not read forwarded messages. Tell me in your own words."
FORWARD_BATCH = 60  # seconds: one notice for a burst of forwards
_turn = {"words": "", "ack": 0, "waits": False, "seen": {}, "last": {}, "id": ""}  # seen: what was on the screen when the words came in; last: the wording of each request shown last, also when seen is not certain
_forward_lock = threading.Lock()
# Never yet: the clock starts at boot, so 0 would silence the first minute after one.
_NEVER = float("-inf")
_forward_at = {"drop": _NEVER, "hook": _NEVER}
_arrived: list[tuple] = []  # messages on their way to the model: their text, or None for a voice note, and what was on the screen
_lock = threading.Lock()


# ---- commands and buttons, without the model -------------------------------

def run(name: str, arg: int | None = None, mid: int | None = None, seen: dict | None = None) -> None:
    """Answer one command. mid is the acknowledgement, which turns into the answer. seen is what was on the screen when it was sent."""
    if name == "item":
        cards.show(f"item:{arg}", mid)
    elif name == "next":
        a = cards.after(0)
        cards.show(f"item:{a['id']}" if a else "needs", mid)
    elif name in ("pause", "resume"):
        core.send(cards.paused(core.set_paused(name == "pause")), mid)
    elif name in ("confirm", "cancel"):
        pid = (seen or {}).get("pending", "")
        if core.pending() and not pid:
            core.send(("That came in while something else was going on, so I am not sure which one you mean. Tap the button under it.", []), mid)
        else:
            settle(pid, name == "confirm", mid)
    else:
        cards.show(name, mid)


def settle(pid: str | None, yes: bool, mid: int | None = None) -> None:
    p = core.settle(pid, yes)
    if "error" in p:
        core.send((cards.esc(p["error"]), [cards.NAV()]), mid)
        return
    core.send(cards.settled(p), p.get("message_id") or mid)
    if mid and p.get("message_id") and p["message_id"] != mid:
        core.api("deleteMessage", chat_id=core.owner(), message_id=mid)


def press(data: str, mid: int) -> str | None:
    """Handle one button, in the message it belongs to. Returns words for a pop-up when nothing changed."""
    verb, *args = data.split(":")[1:]
    if verb == "back":
        cards.back(mid)
    elif verb == "refresh":
        core.github(0)
        cards.go("overview", mid)
    elif verb in ("overview", "needs", "prs"):
        cards.go(verb, mid)
    elif verb in ("pause", "resume"):
        said, now = core.set_paused(verb == "pause"), cards.here(mid)
        if now:
            cards.go(now, mid)
        else:
            core.send(cards.paused(said), mid)
    elif verb == "item":
        cards.go(f"item:{int(args[0])}", mid)
    elif verb == "next":
        a = cards.after(int(args[0]))
        cards.go(f"item:{a['id']}" if a else "needs", mid, f"item:{args[0]}" if int(args[0]) else None)
    elif verb in ("y", "n"):
        if (core.pending() or {}).get("id") != args[0]:
            return core.GONE
        settle(args[0], verb == "y", mid)
    elif verb == "undo":
        rec = core.undo(args[0])
        if "error" in rec:
            return rec["error"]
        cards.go(f"item:{rec['id']}", mid)
    elif verb in ("opt", "posted"):
        a = core.get_ask(args[0])
        if not a or a["key"] != args[1]:
            return "This request changed since. Open it again to see the new one."
        if verb == "posted":
            problem = core.mark_posted(a)
            if problem:
                return problem
        else:
            rec = core.record_answer(a, a["option"][int(args[2])]["answer"], "Chosen with a button")
            if "error" in rec:
                return rec["error"]
        cards.go(f"item:{a['id']}", mid)
    return None


# ---- incoming messages -----------------------------------------------------

def _notice_forward(where: str) -> str | None:
    now = time.monotonic()
    with _forward_lock:
        if now - _forward_at[where] < FORWARD_BATCH:
            return None
        _forward_at[where] = now
        return FORWARD_NOTICE


def _forwarded(where: str) -> str | None:
    """A forward came in. It clears the subject now, not when the notice is out, so a "yes" right after it is not taken for the card before it."""
    try:
        core.saw([], 0)
    except Exception as e:
        core.audit("failed", error=type(e).__name__)
    return _notice_forward(where)


def _reset_forward_notice() -> None:
    with _forward_lock:
        _forward_at.update(drop=_NEVER, hook=_NEVER)


def _is_owner(event) -> bool:
    s = getattr(event, "source", None)
    platform = getattr(s, "platform", "")
    return (str(getattr(platform, "value", platform)) == "telegram"
            and getattr(s, "chat_type", "") in ("dm", "private")
            and str(getattr(s, "user_id", "")) == str(getattr(s, "chat_id", "")) == core.owner())


def _guard(fn, *args) -> None:
    try:
        fn(*args)
    except core.AnswerIndexError as e:
        core.send((cards.esc(str(e)), [cards.NAV()]))
    except Exception as e:
        core.audit("failed", error=type(e).__name__)
        core.send(("That did not work, and nothing was recorded. Please try again.", [cards.NAV()]))


ACK = {"overview": "Getting the overview", "needs": "Getting what waits for you", "next": "Getting the next decision", "prs": "Getting the pull requests",
       "issues": "Getting the issues", "actions": "Getting the latest runs", "proof": "Getting the progress", "pause": "Pausing", "resume": "Starting again",
       "help": "Here is what I can do", "confirm": "Recording it", "cancel": "Dropping it", "item": "Getting that item"}


def acknowledge(text: str, voice: bool = False) -> int:
    """The first reply, from code, before anything slow happens."""
    found = None if voice else commands.match(text)
    said = "🎙️ Got your voice note. Listening…" if voice else f"👀 {ACK[found[0]]}…" if found else "👀 Got it. Looking into it…"
    return core.send((said, []), same_subject=True)


def reading(event) -> dict:
    """What was on the owner's screen when this message was sent. Empty when it changed since: Hermes calls late for a message that had to wait."""
    sent = getattr(event, "timestamp", None)
    sent = sent.timestamp() if hasattr(sent, "timestamp") else time.time()
    c, p = core.on_screen(), core.pending()
    shown = p.get("shown", p["at"]) if p else 0
    covered = p and c.get("card_at", c.get("at", 0) if c.get("id") else 0) > shown  # a request came on top of the proposal
    quoted = getattr(getattr(getattr(event, "raw_message", None), "reply_to_message", None), "message_id", None) or getattr(event, "reply_to_message_id", None)
    other = p and quoted and str(quoted) != str(p["message_id"])  # the owner answers another message
    return {**(c if c.get("changed", 0) <= sent else {}), "pending": p["id"] if p and not covered and not other and shown <= sent else ""}


def arrive(event) -> None:
    """Remember a message that goes to the model, with what was on the screen."""
    text = None if getattr(event, "media_urls", None) else (getattr(event, "text", "") or "").strip()
    with _lock:
        _arrived.append((text, reading(event)))


def _seen(message) -> dict:
    """The reading that belongs to this turn. Empty when that is not certain: a message that waited, or several in one turn."""
    with _lock:
        came, _arrived[:] = list(_arrived), []
    if len(came) != 1 or not isinstance(message, str):
        return {}
    text, seen = came[0]
    if message.startswith("[Repl"):  # the quoted card may be an older one
        seen = {"pending": seen["pending"]}
    return seen if ("[User sent audio" in message if text is None else text and message.strip().endswith(text)) else {}


def _answer_command(text: str, found: tuple, seen: dict) -> None:
    run(*found, acknowledge(text), seen)


def _clear_turn() -> None:
    _turn.update(words="", waits=False, seen={}, last={}, id="")


def on_message(event=None, **_):
    """Every message from the owner, before Hermes starts a model turn."""
    if not _is_owner(event):
        return {"action": "skip", "reason": "owner's private chat only"}
    _turn.update(words="", seen={}, last={}, id="")
    if getattr(getattr(event, "raw_message", None), "forward_origin", None) is not None:
        notice = _forwarded("hook")
        if notice:
            threading.Thread(target=_guard, args=(core.send, (notice, []), None, True), daemon=True).start()
        return {"action": "skip", "reason": "forwarded message"}
    _reset_forward_notice()
    text = getattr(event, "text", "") or ""
    voice = bool(getattr(event, "media_urls", None))
    found = None if voice else commands.match(text)
    if found:
        core.audit("command", name=found[0], arg=found[1])
        threading.Thread(target=_guard, args=(_answer_command, text, found, reading(event)), daemon=True).start()
        return {"action": "skip", "reason": "factory-channel command"}
    if text.startswith("/"):
        return None  # Hermes's own commands, such as /new and /stop
    arrive(event)

    def ack():
        mid = acknowledge(text, voice)
        with _lock:
            old, _turn["ack"] = _turn["ack"], mid
        if old:
            core.api("deleteMessage", chat_id=core.owner(), message_id=old)
    threading.Thread(target=_guard, args=(ack,), daemon=True).start()
    return None


def _take_ack() -> int:
    with _lock:
        mid, _turn["ack"] = _turn["ack"], 0
    return mid


def before_model(user_message=None, sender_id="", platform="", **_):
    """A spoken command is known only after the transcript. Code answers it here, and no model is called."""
    mine = str(sender_id) == core.owner() and str(getattr(platform, "value", platform)) == "telegram"
    if not mine and not (core.dry() and not sender_id and not platform):
        return {"action": "block", "message": "This assistant is only for the owner's private chat."}
    seen = _seen(user_message)
    _turn.update(words=commands.words(user_message), waits=False, seen=seen, last=core.on_screen().get("seen", {}), id=uuid4().hex)
    found = commands.match(user_message)
    if found and not (found[0] in ("confirm", "cancel") and not core.pending()):
        core.audit("command", name=found[0], arg=found[1], voice=True)
        t = threading.Thread(target=_guard, args=(run, *found, _take_ack() or None, seen), daemon=True)
        t.start()
        t.join(20)  # Hermes drops a hook that takes 30 seconds
        return {"action": "block", "message": ABOVE}
    try:
        return {"context": context()}
    except core.AnswerIndexError as e:
        _clear_turn()
        return {"action": "block", "message": str(e)}


TAP = {"en": "👆 Tap *Yes, record it* if I got that right. Nothing is recorded yet.", "pt": "👆 Toque em *Yes, record it* se entendi certo. Nada foi gravado ainda."}


CLAIM = re.compile(r"(?i)^\W*(done|feito|pronto|ok)\b|\b(recorded|approved|merged|saved|sent|(?:have|'ve) passed|passed (?:it |that |them |both |this )?(?:orders? )?on|will be told|gravad[oa]|aprovad[oa]|registrad[oa]|enviad[oa]|anotado)\b")


def final_words(response_text="", **_):
    """While a summary waits for a tap, code writes the closing line, and drops model text that could sound like it is done."""
    if not _turn["waits"]:
        return None
    text = (response_text or "").strip()
    return (text + "\n\n" if text and not CLAIM.search(text) else "") + TAP["pt" if re.search(r"(?i)[ãõçáéíóúê]|\b(não|nao|sim|pra|para|que|uma?|pode|isso|primeiro)\b", _turn["words"]) else "en"]


def after_model(**_):
    turn = _turn["id"]
    _clear_turn()
    core.talked(turn)
    mid = _take_ack()
    if mid:
        core.api("deleteMessage", chat_id=core.owner(), message_id=mid)


async def _pop_up(query, text: str, alert: bool = False) -> bool:
    """Telegram refuses this for a tap that waited too long, such as over a restart. The tap itself still counts."""
    try:
        await query.answer(text, show_alert=alert)
        return True
    except Exception as e:
        core.audit("pop_up_failed", error=type(e).__name__)
        return False


async def on_button(update, _context=None):
    query = update.callback_query
    chat = getattr(query.message, "chat", None)
    if (getattr(chat, "type", None) != "private"
            or str(getattr(chat, "id", "")) != str(query.from_user.id)
            or str(query.from_user.id) != core.owner()):
        await _pop_up(query, "Only the owner can do this in their private chat.", True)
        return
    slow = query.data.split(":")[1] in ("posted", "opt", "y", "refresh", "next", "item", "back", "overview", "needs", "prs")
    if slow:
        await _pop_up(query, "One moment…")
    try:
        problem = await asyncio.to_thread(press, query.data, query.message.message_id)
    except core.AnswerIndexError as e:
        problem = str(e)
    except Exception as e:
        core.audit("button_failed", data=query.data[:40], error=type(e).__name__)
        problem = "That did not work, and nothing was recorded. Please try again."
    told = not slow and await _pop_up(query, problem or "Done", bool(problem))
    if problem and not told:
        await asyncio.to_thread(core.send, (cards.esc(problem), [cards.NAV()]))


def _telegram(app, _adapter):
    from telegram.ext import CallbackQueryHandler, MessageHandler, filters

    async def drop_forward(update, context):
        msg = getattr(update, "message", None) or getattr(update, "effective_message", None)
        chat, user = getattr(msg, "chat", None), getattr(msg, "from_user", None) or getattr(update, "effective_user", None)
        if (getattr(chat, "type", None) == "private"
                and str(getattr(chat, "id", "")) == str(getattr(user, "id", "")) == core.owner()):
            notice = _forwarded("drop")
            if notice:
                await asyncio.to_thread(core.send, (notice, []), None, True)
        # Consume the forward before Hermes batches it with the owner's text.

    app.add_handler(MessageHandler(filters.FORWARDED, drop_forward))
    app.add_handler(CallbackQueryHandler(on_button, pattern=r"^f:[a-z]+(:[0-9a-f]+)*$"))

    def menu():  # after Hermes has set its own menu; the owner's chat has the narrower scope, so this one wins
        time.sleep(5)
        core.api("setMyCommands", commands=[{"command": c, "description": d} for c, d in commands.MENU], scope={"type": "chat", "chat_id": int(core.owner())})
    threading.Thread(target=menu, daemon=True).start()


# ---- the model's narrow tools ----------------------------------------------

def _public(a: dict) -> dict:
    return {**{k: v for k, v in a.items() if k != "key"}, "not_ready_because": core.blocker(a) or None, "checked": [f"{s}: {t}" for s, t in core.gates(a)]}


def status(a):
    gh = core.github()
    return {"time": time.strftime("%F %H:%M"), "worker": core.relay(), "worker_last_messages": core.worker_activity(), "proof": core.proof(),
            "pull_requests": {k: [f"#{p['number']} {p['title']}" for p in v] for k, v in cards.groups(gh).items()} if gh else "GitHub did not answer",
            "waiting_for_owner": [f"{q['id']}. {q['title']}" for q in core.open_asks()], "disk_free_gb": core.disk_gb()}


def asks(a):
    if a.get("number") is None:
        return [{"id": q["id"], "title": q["title"], "recommend": q["recommend"], "when": q["when"], "not_ready_because": core.blocker(q) or None} for q in core.open_asks(every=True)]
    q = core.get_ask(a["number"])
    return _public(q) if q else {"error": "no open item has that number"}


def read(a):
    return core.read_doc(str(a.get("document", "")))


def pr(a):
    return core.pr_detail(a["number"])


def _propose(kind, text, q=None):
    p = core.propose(kind, text, q)
    if "error" in p:
        return p
    mid = core.send(cards.proposal(p))
    core.set_message(p["id"], mid)
    if not mid:
        return {"error": "Telegram did not accept the message, so nothing is waiting"}
    _turn["waits"] = True
    if p.get("replaced"):
        core.send(("Replaced by a newer version.", []), p["replaced"])
    return {"state": "NOT recorded yet: the owner sees your summary and has to tap", "do_next": "In one short line, ask them to tap. Do not repeat the summary."}


def answer(a):
    """The owner answered an open item. Clear words are recorded as they are; anything else goes back for one tap."""
    q = core.get_ask(a["number"])
    if not q or q["key"] in core.answered():
        return {"error": "no open item has that number"}
    if core.blocker(q):
        return {"error": "This item is not ready for the owner: " + core.blocker(q)}
    if q["where"] != "chat":
        cards.show(f"item:{q['id']}", turn=_turn["id"])
        return {"state": "NOT recorded: this one counts only when the owner does it themselves " + ("on GitHub" if q["where"] == "github" else "on their computer"),
                "do_next": "Say in one line that the card above has what to do."}
    seen = _turn["seen"].get("seen", {}).get(str(q["id"]))
    if (seen or _turn["last"].get(str(q["id"])) or q["key"]) != q["key"]:
        cards.show(f"item:{q['id']}", turn=_turn["id"])
        return {"state": "NOT recorded: this request changed after the owner saw it", "do_next": "Say in one line that it changed, and that the card above has the new one to answer."}
    words = _turn["words"]
    bound = seen and (core.names_item(words, q["id"]) or core.current_ask(_turn["seen"]) == q["id"] and not core.names_another(words, q["id"]))
    talked = _turn["seen"].get("talked") and not core.names_item(words, q["id"])
    vague = core.only_yes(words) or not core.picks(words, q)  # no list holds every way to agree, so only an option's own words are sure
    if vague and (talked or (core.pending() or {}).get("ask") == q["id"]):
        bound = False  # yes to what the model said, to the summary that waits for a tap, or to the recommendation?
    if a.get("clear") is True and bound and (core.is_clear(words) or core.picks(words, q)):
        rec = core.record_answer(q, words, "The owner's own words")
        if "error" in rec:
            return rec
        core.send(cards.answered(rec))
        return {"state": "recorded word for word, and shown to the owner with an Undo button", "do_next": "One short line. Do not repeat the answer."}
    return _propose("answer", str(a.get("summary") or ""), q)


def order(a):
    return _propose("instruction", str(a.get("text") or ""))


def think(a):
    return core.think(str(a.get("question", "")))


def _tool(fn):
    def handler(args=None, **_):
        args = args or {}
        try:
            out = fn(args)
        except core.AnswerIndexError as e:
            out = {"error": str(e)}
        except Exception as e:  # the message could hold a path or a value: name the type only
            out = {"error": f"the tool failed ({type(e).__name__})"}
        core.audit("tool", tool=fn.__name__, args={k: str(core.redact(str(v)))[:300] for k, v in args.items()})
        return json.dumps(out, ensure_ascii=False)
    return handler


def context() -> str:
    p, sent = core.pending(), []
    for line in core._read(core.home() / "relay/sent.jsonl", 5_000_000).splitlines()[-3:]:
        try:
            sent.append(json.loads(line)["text"][:700])
        except (ValueError, KeyError):
            pass
    return "\n".join([
        "[Live facts, added by the system. The owner did not write this.]",
        f"Project: {core.cfg()['project']['name']}, {core.repo_url()}. Goal: {core.cfg()['project']['goal']}",
        f"Time: {time.strftime('%F %H:%M')}. Worker: {core.relay()['text']}",
        "Items the owner can answer now: " + ("; ".join(f"{q['id']}. {q['title']}" for q in core.open_asks(cached=True)) or "none"),
        f"Item on the owner's screen: {core.current_ask() or 'none'}",
        "Waiting for a tap: " + (json.dumps({k: p[k] for k in ("kind", "ask", "text")}, ensure_ascii=False) if p else "nothing"),
        "Last answers: " + (json.dumps([{"item": r["id"], "words": r["words"][:200]} for r in list(core.answered().values())[-3:]], ensure_ascii=False)),
        "Last messages you sent (oldest first): " + (json.dumps(sent, ensure_ascii=False) if sent else "none"),
    ])


def _schema(name, description, properties=None, required=()):
    return {"name": name, "description": description, "parameters": {"type": "object", "properties": properties or {}, "required": list(required)}}


def register(ctx):
    integer, string, boolean = {"type": "integer"}, {"type": "string"}, {"type": "boolean"}
    for schema, fn in (
        (_schema("project_status", "What the worker is doing, proof of the goal, open pull requests by who has to act, items for the owner. Use it for any question about progress."), status),
        (_schema("project_asks", "Items waiting for the owner. Without a number: the list. With a number: the full item, what was checked, the recommendation. Read an item before you explain it.", {"number": integer}), asks),
        (_schema("project_read", "Read one project note in full.", {"document": {"type": "string", "enum": list(core.settings.DEFAULTS["docs"])}}, ["document"]), read),
        (_schema("project_pr", "Read one pull request.", {"number": integer}, ["number"]), pr),
        (_schema("project_answer", "The owner has decided an open item. Records their own words, or shows your summary for one tap when they are not clear.",
                 {"number": integer, "clear": {**boolean, "description": "true only if their last message can be read in one way as the answer to this item"},
                  "summary": {**string, "description": "The decision in full sentences, faithful to what they said. For \"do what you recommend\", the recommended option written out."}}, ["number", "clear", "summary"]), answer),
        (_schema("project_order", "The owner gives the worker a new order or priority that is not the answer to an open item. Shows your text for one tap.",
                 {"text": {**string, "description": "The order in full sentences, faithful to what they said, clear without this chat."}}, ["text"]), order),
        (_schema("project_think", "Ask a stronger model that can read the repo. Slow: 1 to 5 minutes. For why, what-if and trade-off questions that the notes do not answer.", {"question": string}, ["question"]), think),
    ):
        ctx.register_tool(name=schema["name"], toolset="factory", schema=schema, handler=_tool(fn), description=schema["description"])
    ctx.register_telegram_handler(_telegram)
    ctx.register_hook("pre_gateway_dispatch", on_message)
    ctx.register_hook("pre_llm_call", before_model)
    ctx.register_hook("transform_llm_output", final_words)
    ctx.register_hook("post_llm_call", after_model)
    ctx.register_hook("pre_tool_call", lambda tool_name="", **_: None if tool_name in ALLOWED else
                      {"action": "block", "message": "This assistant has only the project tools."})
