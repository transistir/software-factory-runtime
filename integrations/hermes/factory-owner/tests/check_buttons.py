"""Buttons through the real python-telegram-bot library, without a network. Run with Hermes's own Python."""
import asyncio
import datetime
import importlib.util
import pathlib
import sys

from telegram import CallbackQuery, Chat, Message, Update, User
from telegram.ext import ApplicationBuilder

sys.path.insert(0, str(pathlib.Path(__file__).parent))
spec = importlib.util.spec_from_file_location("t", pathlib.Path(__file__).with_name("test_channel.py"))
t = importlib.util.module_from_spec(spec)
spec.loader.exec_module(t)
said = []


async def answer(self, text=None, show_alert=False, **_):
    said.append((text, show_alert))
CallbackQuery.answer = answer


async def main():
    case = t.Asks("test_the_example_is_valid")
    case.setUp()
    app = ApplicationBuilder().token("1:x").build()
    t.mod._telegram(app, None)
    a = t.core.get_ask(2)
    data = f"f:opt:2:{a['key']}:0"

    async def tap(user, data):
        said.clear()
        u = User(user, "x", False)
        m = Message(5, datetime.datetime.now(), Chat(user, "private"), text="card")
        up = Update(1, callback_query=CallbackQuery("1", u, "c", message=m, data=data))
        for h in app.handlers[0]:
            if h.check_update(up):
                await h.callback(up, None)
        return said[-1] if said else None
    assert (await tap(7, data))[0] == "Only the owner can do this in their private chat." and "## " not in case.answers()
    assert await tap(42, "other:1") is None
    last = lambda: case.out()[-1]["text"]
    assert await tap(42, f"f:opt:2:{'0' * 8}:0") == ("One moment…", False) and "changed since" in last() and "## " not in case.answers()
    assert await tap(42, data) == ("One moment…", False) and "Recorded" in last() and case.answers().count("## ") == 1
    await tap(42, data)
    assert "already has your answer" in last() and case.answers().count("## ") == 1
    print("buttons ok")

asyncio.run(main())
