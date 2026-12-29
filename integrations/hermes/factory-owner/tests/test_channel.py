"""Run: python3 -m unittest discover -s integrations/hermes/factory-owner/tests"""
import asyncio
import datetime
import importlib.util
import json
import os
import pathlib
import re
import sys
import tempfile
import threading
import time
import types
import unittest
from html.parser import HTMLParser
from unittest.mock import AsyncMock, patch

ROOT = pathlib.Path(__file__).resolve().parents[1] / "plugins/factory-channel"
spec = importlib.util.spec_from_file_location("factory_channel", ROOT / "__init__.py", submodule_search_locations=[str(ROOT)])
mod = importlib.util.module_from_spec(spec)
sys.modules["factory_channel"] = mod
spec.loader.exec_module(mod)
core, cards, commands = mod.core, mod.cards, mod.commands
ME = "42"
HEAD = "a915a393aae02503bf553a27c6304ad3333eb24c"
EXAMPLE = (ROOT.parents[1] / "asks.example.toml").read_text()


def pull(number=160, head=HEAD, **kw):
    return {"number": number, "title": "Tides <screen>", "url": f"https://github.com/o/r/pull/{number}", "draft": False, "head": head, "merge": "CLEAN", "threads": 0,
            "checks_complete": True, "threads_complete": True, "checks": {"ok": ["a", "b"], "bad": [], "wait": [], "optional_bad": []}, "review_clean": True, "seniors": 0, "comments": [], **kw}


class Base(unittest.TestCase):
    def setUp(self):
        self.d = pathlib.Path(tempfile.mkdtemp())
        (self.d / "relay/shifts").mkdir(parents=True)
        (self.d / "project.toml").write_text(f'schema_version = 1\n[project]\nname = "demo"\nrepo = "o/r"\nhome = "{self.d}"\ngoal = "Ship it"\n[owner]\ntelegram_id = "{ME}"\n')
        os.environ.update(FACTORY_PROJECT=str(self.d / "project.toml"), FACTORY_DRY="1")
        (self.d / "asks.toml").write_text(EXAMPLE)
        (self.d / "answers.md").write_text("# Answers\n\nintro\n")
        (self.d / "proof.md").write_text("| Platform | Status | Artifact |\n|---|---|---|\n| Web | building | [run 5](https://x.y/5) |\n| Android | proven | |\n\nMore.\n\n| Unit | What |\n|---|---|\n| M1 | x |\n")
        (self.d / "relay/relay.log").write_text("2026-12-24 10:55:19 waiting 30 min\n")
        self.gh(pull())

    def gh(self, *prs, **kw):
        (self.d / "relay/github.json").write_text(json.dumps({"at": time.time(), "prs": list(prs), "issues": [], "issue_count": 14, "runs": [], **kw}))

    def out(self):
        f = self.d / "outbox.jsonl"
        return [json.loads(x) for x in f.read_text().splitlines()] if f.exists() else []

    def answers(self):
        return (self.d / "answers.md").read_text()

    def keys(self, card):
        return [b for row in card[1] for b in row]


class Asks(Base):
    def test_the_example_is_valid(self):
        good, bad = core.load_asks()
        self.assertEqual(([a["id"] for a in good], bad), ([1, 2], []))

    def test_a_request_that_cannot_stand_alone_is_not_sent(self):
        (self.d / "asks.toml").write_text(EXAMPLE.replace('reason = "It lets', '# reason = "It lets') + '\n[[ask]]\nid = 1\n')
        good, bad = core.load_asks()
        self.assertEqual([a["id"] for a in good], [1])
        self.assertIn("reason is missing", bad[0])
        self.assertIn("used twice", bad[1])
        (self.d / "asks.toml").write_text("not toml [")
        self.assertIn("cannot be read", core.load_asks()[1][0])

    def test_one_broken_request_does_not_hold_back_the_others(self):
        third = EXAMPLE[EXAMPLE.index("[[ask]]\nid = 2"):].replace("id = 2", "id = 3")
        for broken in ('[[ask]]\nid = 9\ntitle = "no end\n', '[[ask]]\nid = 9\nid = 9\n', '[[ask]]\nid = [9]\n', "[[ask]]\nid = 9\nwhy = 2026-12-24\n",
                       '[[ask]]\nid = 9\nwhere = "chat"\noption = [{label = 1, answer = 2026-12-24}]\n'):
            (self.d / "asks.toml").write_text(EXAMPLE + "\n" + broken + "\n" + third)
            good, bad = core.load_asks()
            self.assertEqual([a["id"] for a in good], [1, 2, 3], broken)
            self.assertEqual(len(bad), 1, bad)
        for broken in ("ask = [1]\n", "[ask]\nid = 1\n"):
            (self.d / "asks.toml").write_text(broken)
            good, bad = core.load_asks()
            self.assertEqual((good, len(bad)), ([], 1))

    def test_a_pull_request_needs_its_exact_version(self):
        for sha in ("", "a915a", "main"):
            self.assertTrue(any("sha" in x for x in core.check_ask({**core.get_ask(1), "sha": sha})), sha)
        a = {k: v for k, v in core.get_ask(1).items() if k != "sha"}
        self.assertTrue(any("sha" in x for x in core.check_ask(a)))

    def test_a_github_approval_must_name_this_commit(self):
        a = core.get_ask(1)
        for sha, paste in (("f" * 40, a["paste"]), (HEAD, "I approve the images.")):
            with self.subTest(sha=sha, paste=paste):
                self.assertTrue(any("paste" in error for error in core.check_ask({**a, "sha": sha, "paste": paste})))
        self.assertEqual(core.check_ask({**a, "paste": f"I approve the images at {HEAD}."}), [])
        self.assertIn("sha must be text", core.check_ask({**a, "sha": 1234567}))
        issue = {k: v for k, v in a.items() if k not in ("pr", "sha")}
        self.assertEqual(core.check_ask({**issue, "comment_on": 11, "paste": "Approved."}), [])

    def test_a_changed_request_is_asked_again(self):
        key = core.get_ask(1)["key"]
        for old, new in (("pr = 160 ", "pr = 161 "), ('recommend = "Approve"', 'recommend = "Refuse"'), ("Merging the tide", "Releasing the tide")):
            (self.d / "asks.toml").write_text(EXAMPLE.replace(old, new, 1))
            self.assertNotEqual(core.get_ask(1)["key"], key, new)
        # Its state may move without a new question.
        (self.d / "asks.toml").write_text(EXAMPLE.replace('when = "now" ', 'when = "later" ', 1).replace("# checked_by", "checked_by"))
        self.assertEqual(core.get_ask(1)["key"], key)

    def test_a_secret_is_refused(self):
        a = {**core.get_ask(2), "why": "the password is hunter2222"}
        self.assertTrue(any("password" in x for x in core.check_ask(a)))

    def test_gates_hold_a_request_back(self):
        a = core.get_ask(1)
        self.assertEqual(core.blocker(a), "")
        for change, words in ((pull(head="f" * 40), "changed since"), (pull(checks={"ok": [], "bad": ["lint"], "wait": [], "optional_bad": []}), "lint"),
                              (pull(checks={"ok": ["a"], "bad": [], "wait": ["b"], "optional_bad": []}), "still running"), (pull(threads=2), "still open: 2"), (pull(number=9), "no longer open")):
            self.gh(change)
            self.assertIn(words, core.blocker(a))
            self.assertNotIn(1, [x["id"] for x in core.open_asks()])
            html, keys = cards.item(a)
            self.assertIn("nothing for you to do yet", html)
            self.assertNotIn("Recommended", html)
            self.assertFalse(any("copy_text" in b or b.get("callback_data", "").startswith("f:posted") for row in keys for b in row))

    def test_an_old_reading_of_github_confirms_nothing(self):
        self.gh(pull(), at=time.time() - 3 * 86400)
        self.assertIn("GitHub did not answer", core.blocker(core.get_ask(1)))
        self.assertNotIn(1, [x["id"] for x in core.open_asks()])

    def test_unchecked_things_are_named(self):
        html = cards.item(core.get_ask(1))[0]
        self.assertIn("Senior reviews so far: 0 of 2", html)
        self.assertIn("with no second check", html)

    def test_reading_github(self):
        node = {"number": 1, "title": "t", "url": "u", "isDraft": False, "headRefOid": HEAD, "mergeStateStatus": "CLEAN", "reviewThreads": {"nodes": [{"isResolved": False}, {"isResolved": True}]},
                "comments": {"nodes": [{"author": {"login": "chatgpt-codex-connector"}, "url": "", "body": "Codex Review: Didn't find any major issues.\n\n**Reviewed commit:** `a915a393aa`"},
                                       {"author": {"login": "o"}, "url": "", "body": "Head a915a39\nVERDICT: MERGE"}, {"author": {"login": "o"}, "url": "", "body": "Head 0000000\nVERDICT: MERGE"}, {"author": None, "url": "", "body": "x"},
                                       {"author": {"login": "stranger"}, "url": "", "body": "Head a915a39\nVERDICT: MERGE"}]},
                "commits": {"nodes": [{"commit": {"statusCheckRollup": {"contexts": {"nodes": [
                    {"__typename": "CheckRun", "name": "a", "status": "COMPLETED", "conclusion": "SUCCESS"}, {"__typename": "CheckRun", "name": "b", "status": "IN_PROGRESS", "conclusion": None},
                    {"__typename": "CheckRun", "name": "Visual (not required)", "status": "COMPLETED", "conclusion": "FAILURE"}, {"__typename": "StatusContext", "context": "s", "state": "FAILURE"}]}}}}]}}
        p = core._slim(node)
        self.assertEqual(p["checks"], {"ok": ["a"], "bad": ["s"], "wait": ["b"], "optional_bad": ["Visual (not required)"]})
        self.assertEqual((p["threads"], p["review_clean"], p["seniors"]), (1, True, 1))
        with (self.d / "project.toml").open("a") as h:
            h.write('[gates]\nsenior_reviewers = ["Stranger", "second"]\n')
        self.assertEqual(core._slim(node)["seniors"], 1)
        node["comments"]["nodes"].append({"author": {"login": "second"}, "url": "", "body": "Head a915a39\nVERDICT: MERGE"})
        self.assertEqual(core._slim(node)["seniors"], 2)
        node["commits"]["nodes"][0]["commit"]["statusCheckRollup"] = None
        self.assertEqual(core._slim(node)["checks"]["ok"], [])

    def test_partial_github_pages_hold_the_request(self):
        ask = core.get_ask(1)
        for connection, words in (("contexts", "checks"), ("reviewThreads", "review threads")):
            with self.subTest(connection=connection):
                contexts = {"nodes": [{"__typename": "CheckRun", "name": "lint", "conclusion": "SUCCESS"}],
                            "pageInfo": {"hasNextPage": connection == "contexts"}}
                threads = {"nodes": [], "pageInfo": {"hasNextPage": connection == "reviewThreads"}}
                node = {"number": 160, "title": "title", "url": "url", "isDraft": False, "headRefOid": HEAD, "mergeStateStatus": "CLEAN",
                        "reviewThreads": threads, "comments": {"nodes": []},
                        "commits": {"nodes": [{"commit": {"statusCheckRollup": {"contexts": contexts}}}]}}
                self.gh(core._slim(node))
                self.assertIn(words, core.blocker(ask))
                self.assertNotIn(ask, core.open_asks())
                page = cards.prs()[0]
                self.assertIn("GitHub reading incomplete", page)
                self.assertNotIn("Checks passed", page)
        self.assertIn("reviewThreads(first:100){pageInfo{hasNextPage}", core.QUERY)
        self.assertIn("contexts(first:100){pageInfo{hasNextPage}", core.QUERY)

    def test_an_old_github_cache_cannot_prove_all_pages_were_read(self):
        old = pull()
        del old["checks_complete"], old["threads_complete"]
        self.gh(old)
        self.assertTrue(core.blocker(core.get_ask(1)))


class Cards(Base):
    def test_cards_are_valid_telegram_html(self):
        (self.d / "asks.toml").write_text(EXAMPLE.replace("Nobody has checked", "A <b> & **bold** `code` #75, see https://a.b/c?x=1&y=2. Nobody has checked"))
        self.gh(pull(), pull(161, threads=3), runs=[{"name": "CI <x>", "branch": "main", "url": "https://x/1", "state": "failure"}])
        p = core.propose("instruction", "a < b")
        every = [cards.overview(), cards.needs(), cards.prs(), cards.proof(), cards.issues(), cards.actions(), cards.help_card(), cards.proposal(p)] + [cards.item(core.get_ask(i)) for i in (1, 2)]
        for html, keys in every:
            stack = []

            class P(HTMLParser):
                def handle_starttag(s, tag, attrs):
                    self.assertIn(tag, ("b", "i", "a", "code", "pre"))
                    stack.append(tag)

                def handle_endtag(s, tag):
                    self.assertEqual(stack.pop(), tag)
            P().feed(html)
            self.assertEqual(stack, [])
            self.assertLessEqual(len(html), 4096)
            for b in (b for row in keys for b in row):
                self.assertLessEqual(len(b.get("callback_data", "").encode()), 64)
                if "callback_data" in b:
                    self.assertRegex(b["callback_data"], r"^f:[a-z]+(:[0-9a-f]+)*$")

    def test_overview_links_what_it_names(self):
        self.gh(pull(), pull(161, threads=1), pull(7))
        html, keys = cards.overview()
        for x in ('href="https://github.com/o/r/pulls"', 'href="https://github.com/o/r/pull/161"', 'href="https://github.com/o/r/actions"', 'href="https://github.com/o/r/issues"', 'href="https://x.y/5"', "Needs you: 2", "back at 11:25"):
            self.assertIn(x, html)
        self.assertNotIn("M1", html)
        self.assertRegex(html, r"Waiting for you: <a [^>]*>#160<")
        self.assertRegex(html, r"Agents fixing: <a [^>]*>#161<")
        self.assertIn("f:next:0", [b.get("callback_data") for b in self.keys((html, keys))])

    def test_no_github_reading_is_said_plainly(self):
        (self.d / "relay/github.json").unlink()
        self.assertIn("GitHub did not answer", cards.overview()[0])
        self.assertIn("nothing below is confirmed", core.blocker(core.get_ask(1)))

    def test_a_github_item_can_be_copied(self):
        keys = self.keys(cards.item(core.get_ask(1)))
        self.assertIn("I approve the 10 tide images at a915a393.", [b.get("copy_text", {}).get("text") for b in keys])
        self.assertTrue(any(b.get("url", "").endswith("/issues/160#issue-comment-box") for b in keys))

    def test_long_lists_keep_whole_lines(self):
        self.assertTrue(cards.fit(["<b>x</b>" * 10] * 200).endswith("</b>\n…"))


class Decisions(Base):
    def tap(self, card, start):
        data = next(b["callback_data"] for b in self.keys(card) if b.get("callback_data", "").startswith(start))
        return data, mod.press(data, 5)

    def test_one_tap_records_and_offers_the_next(self):
        card = cards.item(core.get_ask(2))
        data, problem = self.tap(card, "f:opt:2")
        self.assertIsNone(problem)
        self.assertIn("Labelled example data is fine for the first version.", self.answers())
        self.assertTrue((self.d / "relay/WAKE").exists())
        last = self.out()[-1]
        self.assertEqual((last["method"], last["message_id"]), ("editMessageText", 5))
        self.assertIn("Next (1 left)", json.dumps(last, ensure_ascii=False))
        self.assertIn("already has your answer", mod.press(data, 5))
        self.assertEqual(self.answers().count("## "), 1)
        self.assertEqual([a["id"] for a in core.open_asks()], [1])

    def shown(self):
        m = self.out()[-1]
        return m["method"], m.get("message_id"), m["text"], [b.get("callback_data") for row in m["reply_markup"]["inline_keyboard"] for b in row]

    def test_buttons_stay_in_one_message_and_back_returns(self):
        mid = cards.show("overview")
        self.assertNotIn("f:back", self.shown()[3])
        for data, words in (("f:needs", "Now, this holds up work"), ("f:item:1", "1. Accept the 10"), ("f:next:1", "2. Is example data"), ("f:back", "1. Accept the 10"),
                            ("f:back", "Now, this holds up work"), ("f:back", "Goal")):
            self.assertIsNone(mod.press(data, mid))
            method, where, text, keys = self.shown()
            self.assertEqual((method, where), ("editMessageText", mid))
            self.assertIn(words, text)
            self.assertEqual("f:back" in keys, words != "Goal")

    def test_back_after_an_answer_and_on_an_unknown_message(self):
        mid = cards.show("item:2")
        self.tap_in(mid, "f:opt:2")
        self.assertIn("Recorded", self.shown()[2])
        mod.press("f:next:2", mid)
        mod.press("f:back", mid)
        self.assertIn("Recorded", self.shown()[2])
        self.assertTrue(any(k and k.startswith("f:undo") for k in self.shown()[3]))
        mod.press("f:back", 999)
        self.assertIn("Needs you", self.shown()[2])

    def tap_in(self, mid, start):
        self.assertIsNone(mod.press(next(k for k in self.shown()[3] if k and k.startswith(start)), mid))

    def test_pause_keeps_the_page(self):
        mid = cards.show("overview")
        mod.press("f:pause", mid)
        self.assertIn("Paused by you", self.shown()[2])
        self.assertIn("f:resume", self.shown()[3])

    def test_undo_opens_it_again_and_says_so_to_the_worker(self):
        self.tap(cards.item(core.get_ask(2)), "f:opt:2")
        rid = next(iter(core.answered().values()))["rid"]
        self.assertIsNone(mod.press("f:undo:" + rid, 5))
        self.assertLess(self.answers().index("undo: ignore the answer to item 2"), self.answers().index("answer to item 2:"[:10]) + 10_000)
        self.assertTrue(re.search(r"(?m)^## \S+ \S+ undo", self.answers()))
        self.assertEqual(len(core.open_asks()), 2)
        self.assertIn("already taken back", mod.press("f:undo:" + rid, 5))

    def test_an_old_button_cannot_answer_a_changed_question(self):
        data = next(b["callback_data"] for b in self.keys(cards.item(core.get_ask(2))) if b.get("callback_data", "").startswith("f:opt"))
        (self.d / "asks.toml").write_text(EXAMPLE.replace("Labelled example data is fine", "Pay for real data"))
        self.assertIn("changed since", mod.press(data, 5))
        self.assertNotIn("## ", self.answers())

    def test_posted_is_checked_on_github(self):
        card = cards.item(core.get_ask(1))
        self.assertIn("cannot find", self.tap(card, "f:posted")[1])
        (self.d / "comments.json").write_text(json.dumps([{"user": {"login": "stranger"}, "body": "I approve the 10 tide images at a915a393."}]))
        self.assertIn("cannot find", self.tap(card, "f:posted")[1])
        (self.d / "comments.json").write_text(json.dumps([{"user": {"login": "o"}, "body": "I approve the 10 tide images\nat a915a393."}]))
        self.assertIsNone(self.tap(card, "f:posted")[1])
        self.assertNotIn("## ", self.answers())
        self.assertEqual([a["id"] for a in core.open_asks()], [2])

    def test_the_owner_of_an_organization_repository(self):
        p = self.d / "project.toml"
        p.write_text(p.read_text() + 'github = "Maria"\n')
        comment = lambda who: (self.d / "comments.json").write_text(json.dumps([{"user": {"login": who}, "body": "I approve the 10 tide images at a915a393."}]))
        comment("o")
        self.assertFalse(core.approved_on_github(core.get_ask(1)))
        comment("maria")
        self.assertTrue(core.approved_on_github(core.get_ask(1)))

    def with_pr(self):
        """Item 2, a chat question, about pull request 160."""
        (self.d / "asks.toml").write_text(EXAMPLE.replace('where = "chat"\nwhy', f'where = "chat"\npr = 160\nsha = "{HEAD[:8]}"\nwhy'))

    def test_no_way_to_answer_skips_the_checks(self):
        self.with_pr()
        (self.d / "comments.json").write_text(json.dumps([{"user": {"login": "o"}, "body": "I approve the 10 tide images at a915a393."}]))
        option, posted = cards.item(core.get_ask(2)), cards.item(core.get_ask(1))
        self.say("item 2, maybe the example one")
        waits = core.pending()["id"]
        self.gh(pull(checks={"ok": [], "bad": ["lint"], "wait": [], "optional_bad": []}))
        self.assertIn("lint", self.tap(option, "f:opt:2")[1])
        self.assertIn("lint", self.tap(posted, "f:posted")[1])
        self.assertIn("lint", core.settle(waits, True)["error"])
        self.assertIn("lint", core.record_answer(core.get_ask(2), "Yes.", "x")["error"])
        self.assertEqual((core.answered(), "## " in self.answers()), ({}, False))
        self.gh(pull())
        self.assertIsNone(self.tap(option, "f:opt:2")[1])

    def test_answer_and_undo_identify_the_version(self):
        self.with_pr()
        a = core.get_ask(2)
        rec = core.record_answer(a, "Use example data.", "Chosen with a button")
        (self.d / "asks.toml").write_text(EXAMPLE)
        core.undo(rec["rid"])
        for entry in self.answers().split("\n## ")[1:]:
            self.assertIn(a["key"], entry)
            self.assertIn(str(a["pr"]), entry)
            self.assertIn(a["sha"], entry)
        self.assertEqual(self.answers().count("\n## "), 2)

    def test_a_request_changed_during_the_github_check_is_not_settled(self):
        self.with_pr()
        a = core.get_ask(2)

        def changed(*args, **kwargs):
            (self.d / "asks.toml").write_text(EXAMPLE.replace("a915a393", "f" * 8))
            return ""

        with patch.object(core, "_not_ready", side_effect=changed):
            self.assertIn("changed", core.record_answer(a, "Use example data.", "Chosen with a button").get("error", ""))
        (self.d / "asks.toml").write_text(EXAMPLE)
        a = core.get_ask(1)
        with patch.object(core, "_not_ready", return_value=""), patch.object(core, "approved_on_github", side_effect=lambda a: changed() or True):
            self.assertIn("changed", core.mark_posted(a))
        self.assertEqual(core.answered(), {})
        self.assertNotIn("## ", self.answers())

    def test_an_answer_rests_on_a_new_reading(self):
        self.with_pr()
        self.gh(pull(), at=time.time() - 500)
        self.assertEqual(core.blocker(core.get_ask(2)), "")
        self.assertIn("GitHub did not answer", core.record_answer(core.get_ask(2), "Yes.", "x")["error"])

    def test_a_proposal_that_was_not_shown_cannot_be_confirmed(self):
        send, core.send = core.send, lambda *_, **__: 0
        try:
            self.assertIn("nothing is waiting", mod.order({"text": "Android first."})["error"])
        finally:
            core.send = send
        self.assertIsNone(core.pending())
        self.assertIn("error", core.settle(None, True))
        p = core.propose("instruction", "Web first.")  # the bot stopped before the card went out
        self.assertIn("error", core.settle(p["id"], True))
        self.assertNotIn("## ", self.answers())

    def test_two_writes_at_once_lose_nothing(self):
        item = EXAMPLE[EXAMPLE.index("[[ask]]\nid = 2"):]
        (self.d / "asks.toml").write_text("\n".join(item.replace("id = 2", f"id = {i}", 1) for i in range(24)))
        asks = core.load_asks()[0]
        self.assertEqual(len(asks), 24)
        go = threading.Barrier(len(asks))

        def one(a):
            go.wait()
            core.record_answer(a, f"Answer {a['id']}.", "x")
        threads = [threading.Thread(target=one, args=(a,)) for a in asks]
        [t.start() for t in threads]
        [t.join() for t in threads]
        self.assertEqual(len(core.answered()), 24)
        self.assertEqual(self.answers().count("## "), 24)

    def test_one_answer_from_many_taps(self):
        a, go, got = core.get_ask(2), threading.Barrier(12), []

        def one():
            go.wait()
            got.append(core.record_answer(a, "Yes.", "x"))
        threads = [threading.Thread(target=one) for _ in range(12)]
        [t.start() for t in threads]
        [t.join() for t in threads]
        self.assertEqual(sum("error" not in r for r in got), 1)
        self.assertEqual(self.answers().count("## "), 1)

    def say(self, words, **kw):
        if not (self.d / "relay/current.json").exists():
            cards.show("needs")
        self.hear(words)
        return mod.answer({"number": 2, "clear": True, "summary": "Use example data.", **kw})

    def test_clear_words_are_recorded_as_they_are(self):
        r = self.say('"Item two, example data is fine for now."\n[User sent audio: /x/a.ogg]')
        self.assertIn("recorded word for word", r["state"])
        self.assertIn("Item two, example data is fine for now.", self.answers())
        self.assertNotIn("Use example data.", self.answers())

    def test_unclear_words_go_back_for_one_tap(self):
        for words, kw in (("item 2, maybe the example one", {}), ("item 2 example data?", {}), ("yes do that", {}), ("item 2, example data", {"clear": False})):
            r = self.say(words, **kw)
            self.assertIn("NOT recorded", r["state"], words)
            self.assertNotIn("## ", self.answers())
        p = core.pending()
        self.assertIsNone(mod.press("f:y:" + p["id"], 5))
        self.assertIn("Use example data.", self.answers())
        self.assertEqual(mod.press("f:y:" + p["id"], 5), core.GONE)

    def test_a_request_for_more_is_not_an_answer(self):
        cards.show("item:2")
        for words in ("tell me more about this one", "explain it to me", "show me the screens first", "what happens then", "not now", "later", "remind me tomorrow", "more details please", "thanks",
                      "me fala mais sobre isso", "explica melhor", "mostra as telas", "depois eu vejo", "agora não", "mais detalhes", "por que isso importa", "qual a diferença", "obrigado"):
            self.assertIn("NOT recorded", self.say(words)["state"], words)
        self.assertNotIn("## ", self.answers())
        for words in ("hello", "not today", "I need more time", "no idea", "não entendi", "não faço ideia", "thank you!", "I don’t know", "I don't know", "thanks for the info", "obrigado pela ajuda", "hold on", "hi", "não hoje", "one sec", "let me think", "vou pensar", "dunno", "donʼt know", "just a sec", "let me sleep on it", "I'll think", "preciso pensar", "vou ver", "peraí"):
            self.assertIn("NOT recorded", self.say(words)["state"], words)
        self.assertIn("NOT recorded", self.say("Example data is fine?")["state"])
        self.assertNotIn("## ", self.answers())
        for words in ("yes, thanks", "sim, obrigado", "yes", "go with the free one, no paying for now", "do what you recommend about item 4", "sim, pode usar", "faz o que você recomenda", "como você sugeriu"):
            self.assertTrue(core.is_clear(words), words)

    def test_the_words_of_an_option_are_clear(self):
        self.assertIn("recorded word for word", self.say("Item 2: wait for real data.")["state"])
        self.assertIn("Item 2: wait for real data.", self.answers())
        self.assertTrue(core.picks("yes, wait for real data", core.get_ask(2)))
        self.assertTrue(core.picks("Yes, but only on Android", {"option": [{"label": "Yes, but only on Android", "answer": "x"}]}))

    def test_code_closes_a_turn_that_waits_for_a_tap(self):
        self.say("item 2, maybe the example one")
        for claim in ("Done! The worker knows.", "I've passed both orders on.", "I passed it on."):
            self.assertTrue(mod.final_words(response_text=claim).startswith("👆"), claim)
        self.assertRegex(mod.final_words(response_text="I cannot merge."), r"(?s)^I cannot merge\..*Nothing is recorded yet")
        self.say("talvez o exemplo, item 2, não sei")
        self.assertIn("Nada foi gravado", mod.final_words())
        core.settle(None, False)
        self.say("item 2, example data")
        self.assertIsNone(mod.final_words())

    def test_yes_is_enough_when_the_item_is_on_screen(self):
        cards.show("item:2")
        self.assertIn("recorded word for word", self.say("yes do that")["state"])

    def test_chat_words_never_approve_on_github(self):
        mod.before_model(user_message="approve item 1", sender_id=ME, platform="telegram")
        r = mod.answer({"number": 1, "clear": True, "summary": "Approve."})
        self.assertIn("NOT recorded", r["state"])
        self.assertNotIn("## ", self.answers())
        self.assertIn("Copy", json.dumps(self.out()[-1], ensure_ascii=False))

    def test_an_order_needs_a_tap_and_a_newer_one_replaces_it(self):
        mod.order({"text": "Android first."})
        first = core.pending()["id"]
        mod.order({"text": "Web first."})
        self.assertEqual(mod.press("f:y:" + first, 5), core.GONE)
        self.assertNotIn("## ", self.answers())
        mod.settle(None, True)
        self.assertIn("Web first.", self.answers())

    def test_words_belong_to_the_request_that_was_shown(self):
        for words in ("yes do that", "item 2, yes"):
            (self.d / "asks.toml").write_text(EXAMPLE)
            cards.show("item:2")
            (self.d / "asks.toml").write_text(EXAMPLE.replace("Labelled example data is fine", "Pay 900 a month"))
            r = self.say(words)
            self.assertIn("NOT recorded", r["state"], words)
            self.assertIn("Pay 900 a month", self.shown()[2])
            self.assertEqual((core.answered(), core.pending()), ({}, None))
        self.assertIn("recorded word for word", self.say("yes do that")["state"])

    REWORDED = EXAMPLE.replace("Labelled example data is fine", "Pay 900 a month")

    def hear(self, words):
        """The owner's words reach the bot. The model has not used a tool yet."""
        self.arrive(words)
        mod.before_model(user_message=words, sender_id=ME, platform="telegram")

    def tool(self):
        return mod.answer({"number": 2, "clear": True, "summary": "Use example data."})

    def arrive(self, words, sent=None):
        voice = words.endswith("ogg]")
        mod.arrive(types.SimpleNamespace(text="" if voice else words, media_urls=["/x.ogg"] if voice else [], timestamp=datetime.datetime.fromtimestamp(sent or time.time())))

    def test_words_that_waited_while_the_bot_was_busy(self):
        # Hermes does not call on_message for a message that waits for a running turn, or calls it late.
        for late in (None, "yes do that"):
            (self.d / "asks.toml").write_text(EXAMPLE)
            cards.show("item:2")
            sent = time.time()
            time.sleep(0.01)
            (self.d / "asks.toml").write_text(self.REWORDED)
            cards.show("item:2")
            if late:
                self.arrive(late, sent)
            mod.before_model(user_message="yes do that", sender_id=ME, platform="telegram")
            self.assertIn("NOT recorded", self.tool()["state"])
            self.assertEqual(core.answered(), {})

    def test_a_reading_belongs_to_its_own_words(self):
        cards.show("item:2")
        for first, then in ((["why?"], "yes do that"), (["why?", "yes do that"], "why?\n\nyes do that"), (['"x"\n[User sent audio: /x/a.ogg]'], "yes do that")):
            for words in first:
                self.arrive(words)
            mod.before_model(user_message=then, sender_id=ME, platform="telegram")
            self.assertIn("NOT recorded", self.tool()["state"], first)
        core.settle(None, False)
        cards.show("item:2")
        self.hear('"Yes, do that."\n[User sent audio: /x/a.ogg]')
        self.assertIn("recorded word for word", self.tool()["state"])

    def test_confirm_means_the_proposal_that_was_seen(self):
        event = lambda sent: types.SimpleNamespace(text="confirm", media_urls=[], timestamp=datetime.datetime.fromtimestamp(sent),
                                                   source=types.SimpleNamespace(user_id=ME, chat_id=ME, chat_type="dm", platform="telegram"))
        mod.order({"text": "Android first."})
        sent = time.time()
        time.sleep(0.01)
        mod.order({"text": "Web first."})
        mod.run("confirm", None, None, mod.reading(event(sent)))
        self.assertNotIn("## ", self.answers())
        mod.before_model(user_message='"Confirm."\n[User sent audio: /x/a.ogg]', sender_id=ME, platform="telegram")  # waited: nobody knows for how long
        self.assertNotIn("## ", self.answers())
        self.assertIn("Tap the button", self.out()[-1]["text"])
        mod.run("confirm", None, None, mod.reading(event(time.time())))
        self.assertIn("Web first.", self.answers())

    def test_a_held_request_was_not_seen_in_full(self):
        self.with_pr()
        self.gh(pull(threads=1))
        cards.show("item:2")
        cards.show("needs")
        self.gh(pull())
        self.hear("item 2, yes")
        self.assertIn("NOT recorded", self.tool()["state"])
        self.assertEqual(core.answered(), {})

    def test_yes_is_about_the_last_page_only(self):
        self.gh(pull(threads=1))
        for page in ("item:1", "needs", "overview"):  # held back, a list, and no request at all
            cards.show("item:2")
            cards.show(page)
            self.hear("yes do that")
            self.assertIn("NOT recorded", self.tool()["state"], page)
        self.assertEqual(core.answered(), {})

    def test_yes_to_another_message_is_not_an_answer(self):
        for words, between in (("yes", lambda: self.say("item 2, maybe wait for real data")), ("sim, isso", lambda: mod.order({"text": "Android first."})),
                               ("ok", lambda: core.send(("🏁 The worker says the goal is finished.", [cards.NAV()])))):
            cards.show("item:2")
            between()
            self.hear(words)
            self.assertIn("NOT recorded", self.tool()["state"], words)
            self.assertEqual(core.answered(), {})
        self.say("item 2, maybe wait for real data")
        self.hear("item 2, yes")  # yes to the summary, or to the recommendation?
        self.assertIn("NOT recorded", self.tool()["state"])
        self.assertEqual(core.answered(), {})
        self.hear("item 2, wait for real data")
        self.assertIn("recorded word for word", self.tool()["state"])
        core.undo(core.answered()[core.get_ask(2)["key"]]["rid"])
        cards.show("item:2")
        core.settle(None, False)
        mod.acknowledge("why?")  # the bot's own "Got it" is not another subject
        self.hear("yes")
        self.assertIn("recorded word for word", self.tool()["state"])

    def test_yes_after_a_talk_needs_a_tap(self):
        cards.show("item:2")
        self.hear("how is android going?")
        mod.after_model()
        self.hear("yes")
        self.assertIn("NOT recorded", self.tool()["state"])
        self.assertEqual(core.answered(), {})
        core.settle(None, False)
        cards.show("item:2")
        self.hear("how is android going?")
        mod.after_model()
        self.hear("example data is fine")  # says what it is about
        self.assertIn("recorded word for word", self.tool()["state"])

    AGREES = ("yes, thanks", "agreed", "of course", "approve", "perfect", "yes, go for it", "great, thank you", "beleza", "concordo", "fine by me")

    def test_any_agreement_after_a_talk_needs_a_tap(self):
        for words in self.AGREES:
            cards.show("item:2")
            self.hear("how is android going?")
            mod.after_model()
            self.hear(words)
            self.assertIn("NOT recorded", self.tool()["state"], words)
            self.assertEqual(core.answered(), {}, words)
        for words in self.AGREES:  # a summary of this request waits: yes to it, or to the recommendation?
            core.settle(None, False)
            cards.show("item:2")
            self.say("item 2, maybe wait for real data")
            self.hear("item 2, " + words)
            self.assertIn("NOT recorded", self.tool()["state"], words)
            self.assertEqual(core.answered(), {}, words)
        core.settle(None, False)
        cards.show("item:2")
        self.hear("perfect")  # right after its card it can mean nothing else
        self.assertIn("recorded word for word", self.tool()["state"])

    def test_yes_after_a_card_arrived_during_a_talk_needs_a_tap(self):
        self.hear("how is android going?")
        cards.show("item:2")  # the notifier
        mod.after_model()
        self.hear("yes")
        self.assertIn("NOT recorded", self.tool()["state"])
        self.assertEqual(core.answered(), {})

    def test_yes_to_a_card_that_the_model_showed(self):
        cards.show("item:2")
        self.hear("tell me about item 2")
        (self.d / "asks.toml").write_text(self.REWORDED)
        self.assertIn("request changed", self.tool()["state"])
        mod.after_model()
        self.hear("yes")
        self.assertIn("recorded word for word", self.tool()["state"])

    def test_confirm_with_a_newer_card_on_the_screen(self):
        mod.order({"text": "Android first."})
        cards.show("item:2")
        mod.run("confirm", None, None, mod.reading(types.SimpleNamespace()))
        self.assertIn("Tap the button", self.out()[-1]["text"])
        self.assertNotIn("## ", self.answers())
        for between in (lambda: core.send(("🏁 The worker says the goal is finished.", [cards.NAV()])), lambda: cards.show("overview")):
            between()  # neither shows the order again
            mod.run("confirm", None, None, mod.reading(types.SimpleNamespace()))
            self.assertIn("Tap the button", self.out()[-1]["text"])
            self.assertNotIn("## ", self.answers())
        cards.show("item:2")
        old = json.loads((self.d / "relay/current.json").read_text())
        del old["card_at"]  # written before an update of the bot
        (self.d / "relay/current.json").write_text(json.dumps(old))
        self.assertFalse(mod.reading(types.SimpleNamespace())["pending"])
        mod.order({"text": "Web first."})
        mod.run("confirm", None, None, mod.reading(types.SimpleNamespace()))
        self.assertIn("Web first.", self.answers())

    def test_confirm_that_quotes_another_message(self):
        mod.order({"text": "Android first."})
        old = core.pending()["message_id"]
        mod.order({"text": "Web first."})
        now = core.pending()["message_id"]
        quoting = lambda mid: types.SimpleNamespace(raw_message=types.SimpleNamespace(reply_to_message=types.SimpleNamespace(message_id=mid)))
        self.assertNotEqual(old, now)
        self.assertFalse(mod.reading(quoting(old))["pending"])
        self.assertFalse(mod.reading(types.SimpleNamespace(reply_to_message_id=str(old)))["pending"])
        self.assertTrue(mod.reading(quoting(now))["pending"])

    def test_a_quoted_card_may_be_an_old_one(self):
        cards.show("item:2")
        self.arrive("yes")
        mod.before_model(user_message='[Replying to: "2. Is example data fine"]\n\nyes', sender_id=ME, platform="telegram")
        self.assertIn("NOT recorded", self.tool()["state"])
        self.assertEqual(core.answered(), {})

    def moves_on(self, sha):
        """Item 2, a chat question about pull request 160, is now about another commit."""
        (self.d / "asks.toml").write_text(EXAMPLE.replace('where = "chat"\nwhy', f'where = "chat"\npr = 160\nsha = "{sha}"\nwhy'))
        self.gh(pull(head=sha))

    def test_an_answer_that_quotes_a_card_is_not_for_a_commit_never_shown(self):
        for between in (lambda: None, lambda: core.send(("🏁 The worker says the goal is finished.", [cards.NAV()]))):
            self.moves_on(HEAD)
            cards.show("item:2")
            quote = '[Replying to: "2. Is example data fine"]\n\n'
            sent = time.time()
            time.sleep(0.01)
            self.moves_on("b" * 40)
            between()  # a message of the bot that crosses with the owner's words
            self.arrive("approve it", sent)
            mod.before_model(user_message=quote + "approve it", sender_id=ME, platform="telegram")
            for _ in range(2):  # the model may try again in the same turn
                self.assertIn("changed after the owner saw it", self.tool()["state"])
            self.assertEqual((core.answered(), core.pending()), ({}, None))
            self.assertIn("Is example data fine", self.shown()[2])

    def test_the_list_does_not_show_a_new_commit(self):
        self.moves_on(HEAD)
        cards.show("item:2")
        self.moves_on("b" * 40)
        cards.show("needs")
        self.hear("item 2, approve it")
        self.assertIn("changed after the owner saw it", self.tool()["state"])
        self.assertEqual((core.answered(), core.pending()), ({}, None))
        self.moves_on("c" * 40)
        (self.d / "relay/current.json").unlink()
        cards.show("needs")  # only ever in the list, which names no commit
        self.hear("item 2, approve it")
        self.assertIn("NOT recorded", self.tool()["state"])
        self.assertIn("commit " + "c" * 8, re.sub("<[^>]+>", "", self.shown()[2]))
        core.settle(None, False)
        (self.d / "asks.toml").write_text(EXAMPLE)
        cards.show("item:2")
        (self.d / "asks.toml").write_text(EXAMPLE.replace("It lets the work go on", "It costs 900 a month"))  # the list does not show the reason
        cards.show("needs")
        self.hear("item 2, approve it")
        self.assertIn("changed after the owner saw it", self.tool()["state"])
        self.assertEqual(core.answered(), {})

    def test_a_summary_names_the_commit_it_is_for(self):
        self.moves_on(HEAD)
        self.hear("item 2, maybe the example one")  # never shown before
        self.assertIn("NOT recorded", self.tool()["state"])
        self.assertIn("Pull request #160, commit " + HEAD[:8], re.sub("<[^>]+>", "", self.shown()[2]))
        mod.press("f:y:" + core.pending()["id"], 5)
        self.assertIn("Pull request #160, commit " + HEAD[:8], re.sub("<[^>]+>", "", [m["text"] for m in self.out() if "text" in m][-1]))
        cards.show("item:2")
        self.assertIn("Pull request #160, commit " + HEAD[:8], re.sub("<[^>]+>", "", self.shown()[2]))

    def test_words_that_name_another_item(self):
        third = EXAMPLE[EXAMPLE.index("[[ask]]\nid = 2"):].replace("id = 2", "id = 3")
        (self.d / "asks.toml").write_text(EXAMPLE + "\n" + third)
        for words in ("item 3, yes", "3, yes", "yes to 3", "items 3, yes", "item três, sim", "numero 3 sim", "sim para o três"):
            cards.show("item:2")
            self.hear(words)
            self.assertIn("NOT recorded", self.tool()["state"], words)
            self.assertEqual(core.answered(), {})
        core.settle(None, False)
        cards.show("item:2")
        self.hear("yes, for the first 9 months")
        self.assertIn("recorded word for word", self.tool()["state"])

    def test_a_request_seen_in_the_list_is_bound_too(self):
        cards.show("needs")
        (self.d / "asks.toml").write_text(self.REWORDED)
        self.hear("item 2, yes")
        self.assertIn("NOT recorded", self.tool()["state"])
        self.assertIn("Pay 900 a month", self.shown()[2])
        self.assertEqual((core.answered(), core.pending()), ({}, None))

    def test_a_request_never_shown_needs_a_tap(self):
        for page in (None, "overview"):
            if page:
                cards.show(page)
            self.hear("item 2, yes")
            self.assertIn("NOT recorded", self.tool()["state"])
            self.assertEqual(core.answered(), {})
            self.assertEqual(core.pending()["ask"], 2)

    def test_a_second_try_in_the_same_turn_changes_nothing(self):
        cards.show("item:2")
        (self.d / "asks.toml").write_text(self.REWORDED)
        self.hear("yes do that")
        for _ in range(3):
            self.assertIn("NOT recorded", self.tool()["state"])
        self.assertEqual(core.answered(), {})

    def test_a_card_that_comes_after_the_words_does_not_count(self):
        cards.show("item:2")
        event = types.SimpleNamespace(text="yes do that", media_urls=[], source=types.SimpleNamespace(user_id=ME, chat_id=ME, chat_type="dm", platform="telegram"))
        mod.on_message(event=event)
        (self.d / "asks.toml").write_text(self.REWORDED)
        cards.show("item:2")  # the notifier, before the model starts
        mod.before_model(user_message="yes do that", sender_id=ME, platform="telegram")
        cards.show("item:2")  # and once more, before the tool runs
        self.assertIn("NOT recorded", self.tool()["state"])
        self.assertEqual(core.answered(), {})
        self.hear("yes do that")  # a new message, after the new card
        self.assertIn("recorded word for word", self.tool()["state"])

    def test_a_long_list_binds_only_what_it_shows(self):
        second = EXAMPLE[EXAMPLE.index("[[ask]]\nid = 2"):]
        many = "\n".join(second.replace("id = 2", f"id = {i}").replace("Is example data", "Is " + "very " * 40 + "example data") for i in range(2, 40))
        (self.d / "asks.toml").write_text(many)
        cards.show("needs")
        seen = core.on_screen()["seen"]
        self.assertIn("2", seen)
        self.assertNotIn("39", seen)

    def test_nothing_is_decided_on_a_card_that_was_cut(self):
        self.assertIn("too long", mod.order({"text": "Use A & B. " * 290})["error"])
        self.assertEqual((core.pending(), self.out()), (None, []))
        long = EXAMPLE.replace("Nobody has checked real boat times yet", "Nobody has checked. " * 200)
        (self.d / "asks.toml").write_text(long)
        good, bad = core.load_asks()
        self.assertEqual([a["id"] for a in good], [1])
        self.assertIn("too long", bad[0])
        # Links make a card longer than its text.
        (self.d / "asks.toml").write_text(EXAMPLE.replace("Nobody has checked real boat times yet", "#1 " * 600))
        card = cards.item(core.get_ask(2))
        self.assertIn("too long to show", card[0])
        self.assertFalse([b for b in self.keys(card) if b.get("callback_data", "").startswith("f:opt")])
        cards.show("item:2")
        cards.show("needs")
        for words in ("yes do that", "item 2, yes"):
            self.hear(words)
            self.assertIn("NOT recorded", self.tool()["state"])
        self.assertEqual(core.answered(), {})
        p = core.propose("answer", "x" * 3000, {**core.get_ask(1), "title": "&" * 200})
        self.assertTrue(cards.whole(cards.proposal(p)[0]))

    def test_a_card_that_did_not_go_out_is_not_on_screen(self):
        send, core.send = core.send, lambda *_, **__: 0
        try:
            cards.show("item:2")
        finally:
            core.send = send
        self.assertIn("NOT recorded", self.say("yes do that")["state"])

    def test_a_newer_proposal_is_not_lost_when_the_old_one_is_confirmed(self):
        mod.order({"text": "Android first."})
        first, seen, go = core.pending()["id"], threading.Event(), core.time.time
        newer = threading.Thread(target=mod.order, args=({"text": "Web first."},))

        def slow():  # pending() has read the old proposal and now checks its age
            if threading.current_thread() is not newer and not seen.is_set():
                seen.set()
                newer.start()
                newer.join(0.3)
            return go()
        core.time = types.SimpleNamespace(**{**vars(time), "time": slow})
        try:
            core.settle(first, True)
        finally:
            core.time = time
        newer.join()
        self.assertEqual(core.pending()["text"], "Web first.")
        self.assertEqual(self.answers().count("## "), 1)

    def test_a_failed_audit_does_not_retry_a_recorded_order_or_answer(self):
        order = core.propose("instruction", "Web first.")
        core.set_message(order["id"], 1)
        log = self.d / "relay/bridge.jsonl"
        log.unlink()
        log.mkdir()
        self.assertIn("Recorded", core.settle(order["id"], True)["result"])
        self.assertIsNone(core.pending())
        self.assertIn("error", core.settle(order["id"], True))
        self.assertEqual(self.answers().count("Web first."), 1)
        a = core.get_ask(2)
        self.assertIn("rid", core.record_answer(a, "Use example data.", "Chosen with a button"))
        self.assertIn(a["key"], core.answered())

    def test_a_failed_write_keeps_the_order_waiting(self):
        mod.order({"text": "Keep me."})
        (self.d / "answers.md").unlink()
        (self.d / "answers.md").mkdir()
        with self.assertRaises(OSError):
            core.settle(None, True)
        self.assertEqual(core.pending()["text"], "Keep me.")

    def test_a_damaged_index_keeps_the_waiting_answer(self):
        self.say("item 2, maybe the example one")
        p = core.pending()
        index = self.d / "relay/answered.json"
        index.write_text("{broken")
        with self.assertRaises(core.AnswerIndexError):
            core.settle(p["id"], True)
        self.assertEqual(core.pending()["id"], p["id"])
        index.write_text("{}")
        self.assertNotIn("error", core.settle(p["id"], True))
        self.assertIn("Use example data.", self.answers())

    def test_a_failed_answer_index_does_not_write_the_answer_twice(self):
        self.say("item 2, maybe the example one")
        p = core.pending()
        real_write, failed = core._write, {"done": False}

        def flaky(path, text):
            if path.name == "answered.json" and not failed["done"]:
                failed["done"] = True
                raise OSError("disk full")
            return real_write(path, text)

        with patch.object(core, "_write", side_effect=flaky):
            with self.assertRaises(OSError):
                core.settle(p["id"], True)
        self.assertIsNotNone(core.pending())
        self.assertNotIn("error", core.settle(p["id"], True))
        self.assertEqual(self.answers().count("## "), 1)
        self.assertIn("Use example data.", self.answers())
        self.assertIn(core.get_ask(2)["key"], core.answered())

    def test_changed_answer_after_two_failed_index_writes_is_the_newest(self):
        a = core.get_ask(2)
        first, second = (o["answer"] for o in a["option"][:2])
        real_write, left = core._write, {"n": 2}

        def flaky(path, text):
            if path.name == "answered.json" and left["n"]:
                left["n"] -= 1
                raise OSError("disk full")
            return real_write(path, text)

        with patch.object(core, "_write", side_effect=flaky):
            for words in (first, second):
                with self.assertRaises(OSError):
                    core.record_answer(a, words, "Chosen with a button")
            rec = core.record_answer(a, first, "Chosen with a button")
        self.assertEqual(rec["words"], first)
        newest = self.answers().split("\n## ")[1]
        self.assertEqual(newest.split("\n\n")[2], first)
        self.assertEqual(core.answered()[a["key"]]["words"], first)

    def test_old_orders_expire(self):
        mod.order({"text": "x"})
        p = core.pending()
        (self.d / "relay/pending.json").write_text(json.dumps({**p, "at": p["at"] - 1801}))
        self.assertIn("error", core.settle(p["id"], True))

    def test_a_damaged_answer_index_blocks_reads_and_writes(self):
        a = core.get_ask(2)
        index = self.d / "relay/answered.json"
        self.assertEqual(core.answered(), {})
        for broken in ('{"unfinished":', "[]", '{"key": null}'):
            with self.subTest(broken=broken):
                index.write_text(broken)
                with self.assertRaisesRegex(ValueError, "answered.json"):
                    core.open_asks()
                reply = json.loads(mod._tool(mod.answer)({"number": 2, "clear": True, "summary": "Use example data."}))
                self.assertIn("answered.json", reply["error"])
                with self.assertRaisesRegex(ValueError, "answered.json"):
                    core.record_answer(a, "Use example data.", "Chosen with a button")
                self.assertEqual(index.read_text(), broken)
                self.assertNotIn("## ", self.answers())

    def test_answer_index_is_synced_before_replacing_the_file(self):
        index = self.d / "relay/answered.json"
        index.write_text("{}")
        with patch.object(core.os, "fsync", side_effect=OSError("disk full")):
            with self.assertRaises(OSError):
                core._write(index, "{ }")
        self.assertEqual(index.read_text(), "{}")

    def test_secrets_are_never_recorded(self):
        for words in ("item 2 the password is hunter2222", "item 2 use 12345678" + ":AA" + "x" * 32):
            self.assertIn("error", self.say(words))
        self.assertIn("error", mod.order({"text": "a senha é abacaxi123"}))
        self.assertNotIn("## ", self.answers())

    def test_secrets_never_reach_the_log(self):
        token = "12345678" + ":AA" + "x" * 32
        for text in ("the password is hunter2222", "the password is: hunter2222", "a senha é abacaxi123", "x" * 280 + " " + token):
            mod._tool(mod.order)({"text": text})
            mod._tool(mod.think)({"question": text})
            mod._tool(mod.answer)({"number": 2, "clear": True, "summary": text})
        core.audit("x", deep=[{"a": "the password is hunter2222"}])
        kept = "".join(f.read_text() for f in self.d.rglob("*") if f.is_file())
        for secret in ("hunter2222", "abacaxi123", "12345678:"):
            self.assertNotIn(secret, kept)
        self.assertIn("looks like a password", (self.d / "relay/bridge.jsonl").read_text())

    def test_pause_and_resume(self):
        mod.run("pause")
        self.assertTrue(core.relay()["paused"])
        self.assertIn("Resume", json.dumps(self.out()[-1]))
        mod.run("resume")
        self.assertFalse(core.relay()["paused"])


class Talking(Base):
    def event(self, text="", user=ME, platform="telegram", chat=None, media=()):
        return types.SimpleNamespace(text=text, media_urls=list(media), source=types.SimpleNamespace(user_id=user, chat_id=chat or user, chat_type="dm" if chat is None else "group", platform=types.SimpleNamespace(value=platform)))

    def wait(self, n):
        for _ in range(100):
            if len(self.out()) >= n:
                return self.out()
            time.sleep(0.02)
        self.fail(f"expected {n} messages, got {self.out()}")

    def test_a_command_is_acknowledged_then_answered_in_place(self):
        self.assertEqual(mod.on_message(event=self.event("what's pending?"))["action"], "skip")
        first, second = self.wait(2)
        self.assertEqual((first["method"], second["method"], second["message_id"]), ("sendMessage", "editMessageText", 1))
        self.assertIn("Getting what waits for you", first["text"])
        self.assertIn("Needs you: 2", second["text"])

    def test_a_skipped_hook_cannot_reuse_earlier_words(self):
        cards.show("item:2")
        words = "item 2 use labelled example data"
        with patch.object(mod.threading, "Thread"):
            for reset in ("message", "after_model"):
                with self.subTest(reset=reset):
                    mod.on_message(event=self.event(words))
                    mod.before_model(user_message=words, sender_id=ME, platform="telegram")
                    if reset == "message":
                        mod.on_message(event=self.event("stop and use real data only"))
                    else:
                        mod.after_model()
                    result = mod.answer({"number": 2, "clear": True, "summary": "Use real data."})
                    self.assertIn("NOT recorded", result["state"])
                    self.assertEqual(core.answered(), {})
                    mod._arrived.clear()

    def test_context_uses_only_saved_github_data(self):
        self.gh(pull(), at=time.time() - 601)
        with patch.object(core, "dry", return_value=False), patch.object(core, "fetch_github", return_value=None) as fetch:
            self.assertIn("Accept the 10 new tide screen images", mod.context())
            fetch.assert_not_called()
            (self.d / "relay/github.json").unlink()
            self.assertNotIn("Accept the 10 new tide screen images", mod.context())
            fetch.assert_not_called()

    def test_free_words_and_voice_are_acknowledged_and_passed_on(self):
        self.assertIsNone(mod.on_message(event=self.event("why is android slow?")))
        self.assertIn("Got it", self.wait(1)[0]["text"])
        time.sleep(0.05)
        mod.after_model()
        self.assertEqual(self.wait(2)[-1]["method"], "deleteMessage")
        self.assertIsNone(mod.on_message(event=self.event("", media=["/x.ogg"])))
        self.assertIn("voice note", self.wait(3)[-1]["text"])
        time.sleep(0.05)
        mod.after_model()

    def test_forwarded_words_are_dropped(self):
        with patch.object(mod, "_notice_forward", return_value=None):
            for words in ("pause", "confirm", "item 2 use real data only"):
                with self.subTest(words=words), patch.object(mod.threading, "Thread") as thread:
                    event = self.event(words)
                    event.raw_message = types.SimpleNamespace(forward_origin=object())
                    self.assertEqual(mod.on_message(event=event), {"action": "skip", "reason": "forwarded message"})
                    thread.assert_not_called()
        self.assertEqual(mod._arrived, [])

    def test_forwards_are_caught_before_telegram_can_batch_them(self):
        forwarded = object()
        handlers = []
        telegram = types.ModuleType("telegram")
        telegram.ext = types.SimpleNamespace(
            CallbackQueryHandler=lambda callback, **_: ("button", callback),
            MessageHandler=lambda filters, callback: (filters, callback),
            filters=types.SimpleNamespace(FORWARDED=forwarded),
        )
        app = types.SimpleNamespace(add_handler=handlers.append)
        with patch.dict(sys.modules, {"telegram": telegram, "telegram.ext": telegram.ext}), patch.object(mod.threading, "Thread"):
            mod._telegram(app, None)
        self.assertIs(handlers[0][0], forwarded)  # first match in Hermes's message handler group

    def test_a_dropped_forward_tells_the_owner_once(self):
        with patch.object(mod.threading, "Thread"):
            mod.on_message(event=self.event("a normal message"))
        mod._arrived.clear()
        forwarded, handlers = object(), []
        telegram = types.ModuleType("telegram")
        telegram.ext = types.SimpleNamespace(
            CallbackQueryHandler=lambda callback, **_: ("button", callback),
            MessageHandler=lambda filters, callback: (filters, callback),
            filters=types.SimpleNamespace(FORWARDED=forwarded),
        )
        app = types.SimpleNamespace(add_handler=handlers.append)
        with patch.dict(sys.modules, {"telegram": telegram, "telegram.ext": telegram.ext}), patch.object(mod.threading, "Thread"):
            mod._telegram(app, None)
        drop = handlers[0][1]
        msg = types.SimpleNamespace(chat=types.SimpleNamespace(type="private", id=int(ME)), from_user=types.SimpleNamespace(id=int(ME)))
        update = types.SimpleNamespace(message=msg, effective_message=msg, effective_user=msg.from_user)
        with patch.object(mod.time, "monotonic", return_value=5.0):  # five seconds after boot
            asyncio.run(drop(update, None))
        self.assertEqual(len(self.out()), 1)
        self.assertIn("forwarded messages", self.out()[0]["text"])
        with patch.object(mod.time, "monotonic", return_value=6.0):
            asyncio.run(drop(update, None))
        self.assertEqual(len(self.out()), 1)
        other = types.SimpleNamespace(chat=types.SimpleNamespace(type="private", id=7), from_user=types.SimpleNamespace(id=7))
        asyncio.run(drop(types.SimpleNamespace(message=other, effective_message=other, effective_user=other.from_user), None))
        self.assertEqual(len(self.out()), 1)

    def test_the_forward_hook_tells_the_owner_once(self):
        with patch.object(mod.threading, "Thread"):
            mod.on_message(event=self.event("a normal message"))
        mod._arrived.clear()
        event = self.event("forwarded text")
        event.raw_message = types.SimpleNamespace(forward_origin=object())
        self.assertEqual(mod.on_message(event=event), {"action": "skip", "reason": "forwarded message"})
        self.wait(1)
        self.assertEqual(len(self.out()), 1)
        self.assertIn("forwarded messages", self.out()[0]["text"])
        with patch.object(mod.threading, "Thread") as thread:
            self.assertEqual(mod.on_message(event=event), {"action": "skip", "reason": "forwarded message"})
            thread.assert_not_called()
        self.assertEqual(len(self.out()), 1)
        self.assertEqual(mod._arrived, [])

    def test_the_first_message_after_a_boot_may_be_a_forward(self):
        fresh = importlib.util.spec_from_file_location("factory_channel_fresh", ROOT / "__init__.py", submodule_search_locations=[str(ROOT)])
        booted = importlib.util.module_from_spec(fresh)
        with patch.dict(sys.modules, {"factory_channel_fresh": booted}):
            fresh.loader.exec_module(booted)
            with patch.object(booted.time, "monotonic", return_value=5.0):
                for where in ("drop", "hook"):
                    self.assertEqual(booted._notice_forward(where), booted.FORWARD_NOTICE)
                    self.assertIsNone(booted._notice_forward(where))

    def forward(self, where):
        """A forward comes in on one of its two paths. Returns the call that sends the notice, not made yet, or None."""
        late = []
        if where == "hook":
            event = self.event("forwarded text")
            event.raw_message = types.SimpleNamespace(forward_origin=object())
            with patch.object(mod.threading, "Thread", side_effect=lambda target, args, daemon: types.SimpleNamespace(start=lambda: late.append(lambda: target(*args)))):
                self.assertEqual(mod.on_message(event=event)["action"], "skip")
        else:
            handlers, telegram = [], types.ModuleType("telegram")
            telegram.ext = types.SimpleNamespace(CallbackQueryHandler=lambda callback, **_: callback, MessageHandler=lambda _, callback: callback,
                                                 filters=types.SimpleNamespace(FORWARDED=object()))
            with patch.dict(sys.modules, {"telegram": telegram, "telegram.ext": telegram.ext}), patch.object(mod.threading, "Thread"):
                mod._telegram(types.SimpleNamespace(add_handler=handlers.append), None)
            msg = types.SimpleNamespace(chat=types.SimpleNamespace(type="private", id=int(ME)), from_user=types.SimpleNamespace(id=int(ME)))

            async def hold(fn, *args):
                late.append(lambda: fn(*args))
            with patch.object(mod.asyncio, "to_thread", hold):
                asyncio.run(handlers[0](types.SimpleNamespace(message=msg), None))
        return late[0] if late else None

    def test_a_yes_right_after_a_forward_is_not_for_the_card_before_it(self):
        for where in ("drop", "hook"):
            mod._reset_forward_notice()
            for notice in (True, False):  # the second forward of a burst gets no notice, and counts all the same
                with self.subTest(where=where, notice=notice):
                    cards.show("item:2")
                    self.assertEqual(core.current_ask(), 2)
                    self.assertEqual(self.forward(where) is not None, notice)  # it is still on its way
                    self.assertFalse(core.current_ask())

    def test_a_late_forward_notice_leaves_a_newer_card_alone(self):
        for where in ("drop", "hook"):
            with self.subTest(where=where):
                mod._reset_forward_notice()
                late = self.forward(where)
                cards.show("item:2")
                late()
                self.assertIn("forwarded messages", self.out()[-1]["text"])
                self.assertEqual(core.current_ask(), 2)

    def test_a_forward_does_not_uncover_the_proposal_under_a_newer_card(self):
        for where in ("drop", "hook"):
            with self.subTest(where=where):
                mod._reset_forward_notice()
                mod.order({"text": "Android first."})
                self.assertTrue(mod.reading(self.event("confirm"))["pending"])
                time.sleep(0.01)
                cards.show("item:2")
                self.assertFalse(mod.reading(self.event("confirm"))["pending"])
                for _ in range(2):
                    self.forward(where)
                    self.assertFalse(mod.reading(self.event("confirm"))["pending"])
                cards.show("overview")  # does not show the order again either
                self.assertFalse(mod.reading(self.event("confirm"))["pending"])

    def test_a_forward_is_skipped_when_the_screen_cannot_be_written(self):
        event = self.event("pause")
        event.raw_message = types.SimpleNamespace(forward_origin=object())
        with patch.object(core, "saw", side_effect=OSError("disk full")), patch.object(mod.threading, "Thread"):
            self.assertEqual(mod.on_message(event=event), {"action": "skip", "reason": "forwarded message"})

    def test_a_failed_forward_notice_still_skips_the_message(self):
        with patch.object(mod.threading, "Thread"):
            mod.on_message(event=self.event("a normal message"))
        mod._arrived.clear()
        event = self.event("pause")
        event.raw_message = types.SimpleNamespace(forward_origin=object())
        calls, real_send = [], core.send

        def send(card, *args, **kwargs):
            calls.append(card)
            if len(calls) == 1:
                raise OSError("disk full")
            return real_send(card, *args, **kwargs)

        with patch.object(core, "send", side_effect=send):
            self.assertEqual(mod.on_message(event=event), {"action": "skip", "reason": "forwarded message"})
            self.wait(1)
        self.assertIn("forwarded messages", calls[0][0])

    def test_a_second_message_does_not_clear_a_waiting_summary(self):
        mod.order({"text": "Android first."})
        try:
            with patch.object(mod.threading, "Thread"):
                mod.on_message(event=self.event("one more thing"))
            words = mod.final_words(response_text="Done, I recorded it.")
            self.assertIsNotNone(words)
            self.assertIn("Nothing is recorded yet", words)
            self.assertNotIn("Done, I recorded it.", words)
        finally:
            mod._arrived.clear()
            mod._clear_turn()
            mod.after_model()

    def test_the_stronger_model_gets_a_minimal_environment_and_redacts_output(self):
        p = self.d / "project.toml"
        with p.open("a") as h:
            h.write('[worker]\nthink = ["fake-model"]\n')
        allowed = {
            "PATH": "/custom/bin",
            "HOME": "/home/owner",
            "CLAUDE_CONFIG_DIR": "/claude",
            "CODEX_HOME": "/codex",
            "XDG_CONFIG_HOME": "/xdg-config",
            "XDG_DATA_HOME": "/xdg-data",
        }
        with patch.dict(os.environ, {**allowed, "UNLISTED_SETTING": "not-for-the-model"}):
            with patch.object(core, "dry", return_value=False), patch.object(core, "_run", return_value="api key is fake-example") as run:
                result = core.think("What changed?")
        self.assertNotIn("fake-example", result["answer"])
        self.assertEqual(run.call_args.kwargs.get("env"), allowed)
        with patch.dict(os.environ, allowed):
            os.environ.pop("CODEX_HOME")
            with patch.object(core, "dry", return_value=False), patch.object(core, "_run", return_value="ok") as run:
                core.think("What changed?")
        self.assertNotIn("CODEX_HOME", run.call_args.kwargs.get("env"))

    def test_the_stronger_model_finds_a_command_outside_usr_bin(self):
        p = self.d / "project.toml"
        with p.open("a") as h:
            h.write('[worker]\nthink = ["fake-think"]\n')
        bindir = self.d / "local-bin"
        bindir.mkdir()
        script = bindir / "fake-think"
        script.write_text(
            "#!/bin/sh\n"
            "printf 'path=%s\\n' \"$PATH\"\n"
            "printf 'home=%s\\n' \"$HOME\"\n"
            "printf 'claude=%s\\n' \"$CLAUDE_CONFIG_DIR\"\n"
            "printf 'codex=%s\\n' \"$CODEX_HOME\"\n"
            "printf 'xdg-config=%s\\n' \"$XDG_CONFIG_HOME\"\n"
            "printf 'xdg-data=%s\\n' \"$XDG_DATA_HOME\"\n"
            "printf 'other=%s\\n' \"$UNLISTED_SETTING\"\n",
        )
        script.chmod(0o755)
        allowed = {
            "PATH": str(bindir),
            "HOME": "/home/owner",
            "CLAUDE_CONFIG_DIR": "/claude",
            "CODEX_HOME": "/codex",
            "XDG_CONFIG_HOME": "/xdg-config",
            "XDG_DATA_HOME": "/xdg-data",
        }
        with patch.dict(os.environ, {**allowed, "UNLISTED_SETTING": "must-not-pass"}):
            with patch.object(core, "dry", return_value=False):
                result = core.think("What changed?")
        answer = result.get("answer", "")
        self.assertIn(f"path={bindir}", answer)
        self.assertIn("home=/home/owner", answer)
        self.assertIn("claude=/claude", answer)
        self.assertIn("codex=/codex", answer)
        self.assertIn("xdg-config=/xdg-config", answer)
        self.assertIn("xdg-data=/xdg-data", answer)
        self.assertTrue(answer.endswith("other="))
        self.assertNotIn("must-not-pass", answer)

    def test_strangers_get_nothing(self):
        for e in (self.event("overview", user="1"), self.event("overview", platform="slack"),
                  self.event("overview", chat="-100"), self.event("overview", chat=ME), None):
            with self.subTest(event=e):
                self.assertEqual(mod.on_message(event=e)["action"], "skip")
        with patch.object(core, "dry", return_value=False), patch.object(mod, "context") as context:
            self.assertEqual(mod.before_model(user_message="pause", sender_id="1", platform="telegram")["action"], "block")
            context.assert_not_called()
        self.assertFalse(core.relay()["paused"])
        self.assertEqual(self.out(), [])

    def test_a_button_requires_the_owners_private_chat(self):
        for chat in (types.SimpleNamespace(id=ME, type="group"), types.SimpleNamespace(id=-100, type="supergroup"), None):
            with self.subTest(chat=chat), patch.object(mod, "press") as press:
                query = types.SimpleNamespace(from_user=types.SimpleNamespace(id=ME), answer=AsyncMock(),
                                              message=types.SimpleNamespace(chat=chat, message_id=5), data="f:needs")
                asyncio.run(mod.on_button(types.SimpleNamespace(callback_query=query)))
                press.assert_not_called()
                self.assertTrue(query.answer.call_args.kwargs["show_alert"])

    def test_a_tap_counts_when_telegram_refuses_the_pop_up(self):
        def tap(data, mid):
            query = types.SimpleNamespace(from_user=types.SimpleNamespace(id=ME), answer=AsyncMock(side_effect=RuntimeError("Query is too old")),
                                          message=types.SimpleNamespace(chat=types.SimpleNamespace(id=ME, type="private"), message_id=mid), data=data)
            asyncio.run(mod.on_button(types.SimpleNamespace(callback_query=query)))
        mid = cards.show("item:2")
        option = next(b["callback_data"] for b in self.keys(cards.item(core.get_ask(2))) if b.get("callback_data", "").startswith("f:opt:2"))
        tap(option, mid)
        self.assertIn("Labelled example data is fine", self.answers())
        rid = next(iter(core.answered().values()))["rid"]
        tap("f:undo:" + rid, mid)
        self.assertEqual(core.answered(), {})
        n = len(self.out())
        tap("f:undo:" + rid, mid)  # nothing to undo: the pop-up that says so did not arrive, so a message does
        self.assertIn("already taken back", self.wait(n + 1)[-1]["text"])

    def test_a_spoken_command_never_reaches_the_model(self):
        r = mod.before_model(user_message='"Next."\n[User sent audio: /x/n.ogg]', sender_id=ME, platform="telegram")
        self.assertEqual(r["action"], "block")
        self.assertIn("Accept the 10 new tide screen images", self.out()[-1]["text"])

    def test_phrases(self):
        clip = '"%s"\n[User sent audio: /x/n.ogg]'
        for want, texts in {
            "overview": ["overview", "/overview", "/overview@some_bot", "Status?", "What's going on?", "What’s happening?", "show me the overview please", "Resumo", "Como está o projeto?", clip % "Visão geral."],
            "needs": ["whats pending?", "whats pending on me?", "What do you need from me?", "o que você precisa de mim?", "/needs", "pendências", "What needs me"],
            "next": ["next", "guide me through each", "próximo", "/next"], "prs": ["PRs", "show me the pull requests"], "proof": ["mvp", "progress"],
            "pause": ["pause", "Pause the work please", "pausar"], "resume": ["resume", "continuar"], "help": ["/start", "ajuda"],
            "confirm": ["confirm", "Yes, confirm it", "Pode confirmar!", clip % "Confirm.", '[Replying to: "New order:\n\nx"]\n\n' + clip % "Confirmed."], "cancel": ["Cancel that.", clip % "Cancela."],
        }.items():
            for t in texts:
                self.assertEqual((commands.match(t) or [None])[0], want, t)
        self.assertEqual(commands.match("show me item 10"), ("item", 10))
        for t in ("don't confirm", "não confirma", "confirm?", "yes", "pause?", "what is pending on android?", "help me understand item 10", "item 10 example data is fine", "resume the android job first", "", None, [{"type": "text"}]):
            self.assertIsNone(commands.match(t), t)

    def test_item_words(self):
        for t in ("item 11 yes", "Item eleven, yes.", "#11 yes", "11: yes"):
            self.assertTrue(core.names_item(t, 11), t)
        for t in ("item 110 yes", "it takes 11 days", "yes"):
            self.assertFalse(core.names_item(t, 11), t)

    def test_registration_and_tool_gate(self):
        class C:
            tools, hooks = {}, {}

            def register_tool(s, **k): s.tools[k["name"]] = k
            def register_hook(s, n, f): s.hooks[n] = f
            def register_telegram_handler(s, f): s.tg = f
        c = C()
        mod.register(c)
        self.assertLessEqual(set(c.tools), mod.ALLOWED)
        self.assertEqual(c.hooks["pre_tool_call"](tool_name="terminal", args={})["action"], "block")
        self.assertIsNone(c.hooks["pre_tool_call"](tool_name="project_status", args={}))
        self.assertIn("Is example data fine", c.hooks["pre_llm_call"](user_message="oi")["context"])
        self.assertEqual(json.loads(c.tools["project_asks"]["handler"]({"number": 2}))["id"], 2)
        self.assertIn("error", json.loads(c.tools["project_read"]["handler"]({"document": "../../.ssh/id_rsa"})))
        self.assertIn("error", json.loads(c.tools["project_answer"]["handler"]({})))


class Notifier(Base):
    def setUp(self):
        super().setUp()
        sys.path.insert(0, str(ROOT))
        import notify
        self.n = notify
        old = time.time() - 600
        os.utime(self.d / "asks.toml", (old, old))

    def at(self, hhmm):
        return time.mktime(time.strptime("2030-01-02 " + hhmm, "%Y-%m-%d %H:%M"))

    def test_urgent_once_then_the_morning_overview(self):
        st = self.n.load()
        self.n.step(st, self.at("23:30"))
        self.assertEqual(self.out(), [])
        for _ in range(4):
            self.n.step(st, self.at("08:00"))
        self.assertEqual(len(self.out()), 2)
        self.n.step(st, self.at("09:00"))
        self.n.step(st, self.at("09:01"))
        self.assertEqual(len(self.out()), 3)
        self.assertIn("Goal", self.out()[-1]["text"])

    def test_a_held_request_waits(self):
        self.gh(pull(threads=1))
        st = self.n.load()
        for _ in range(3):
            self.n.step(st, self.at("08:00"))
        self.assertEqual(len(self.out()), 1)

    def test_a_damaged_answer_index_does_not_silence_the_log(self):
        st = self.n.load()
        st["sent"] = [a["key"] for a in core.load_asks()[0]]
        (self.d / "relay/answered.json").write_text("{broken")
        with (self.d / "relay/relay.log").open("a") as h:
            h.write("t disk under 2 GB free, waiting 30 min\n")
        self.n.step(st, self.at("08:00"))
        texts = [m["text"] for m in self.out()]
        self.assertEqual(sum("answered.json" in t for t in texts), 1, texts)
        self.assertEqual(sum("less than 2 GB" in t for t in texts), 1, texts)
        self.n.step(st, self.at("08:01"))
        self.assertEqual(sum("answered.json" in m["text"] for m in self.out()), 1)

    def test_a_long_log_is_read_from_its_end(self):
        with (self.d / "relay/relay.log").open("a") as h:
            h.write("2026-12-24 11:00:00 é waiting 30 min\n" * 150_000 + "2026-12-24 12:00:00 goal reported done\n")
        self.assertIn("finished", core.relay()["text"])
        (self.d / "short.log").write_text("é one\ntwo\n")
        self.assertEqual(core._tail(self.d / "short.log"), "é one\ntwo\n")
        self.assertEqual(core._tail(self.d / "short.log", 6), "two\n")  # a line that was cut is left out
        self.assertEqual(core._tail(self.d / "none.log"), "")
        (self.d / "relay/sent.jsonl").write_text('{"text": "old card"}\n' * 260_000 + '{"text": "newest card"}\n')
        self.assertIn("newest card", mod.context())

    def test_only_events_that_matter(self):
        st = self.n.load()
        st["sent"] = [a["key"] for a in core.load_asks()[0]]
        with (self.d / "relay/relay.log").open("a") as h:
            h.write("t handing off to second\nt disk under 2 GB free, waiting 30 min\nt disk under 2 GB free, waiting 30 min\n")
        self.n.step(st, self.at("08:00"))
        self.n.step(st, self.at("08:01"))
        self.assertEqual(len(self.out()), 1)
        self.assertIn("less than 2 GB", self.out()[0]["text"])

    def test_the_worker_is_told_about_a_card_that_is_too_long(self):
        (self.d / "asks.toml").write_text(EXAMPLE.replace("Nobody has checked real boat times yet", "#1 " * 600))
        self.n.step(self.n.load(), self.at("23:30"))
        self.assertRegex((self.d / "asks-errors.txt").read_text(), "ask 2: .*too long")

    def test_the_worker_is_told_about_a_broken_request(self):
        (self.d / "asks.toml").write_text("[[ask]]\nid = 3\n")
        self.n.step(self.n.load(), self.at("08:00"))
        self.assertIn("ask 3: title is missing", (self.d / "asks-errors.txt").read_text())


if __name__ == "__main__":
    unittest.main()
