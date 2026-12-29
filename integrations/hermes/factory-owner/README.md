# factory-owner: the human channel as a Hermes profile

One Telegram bot for one owner and one project. It implements the owner's part of
[part 15, human channel](https://github.com/luandro/software-factory/blob/main/spec/15-human-channel.md) with
files instead of the ledger, so it works before the factory runtime has its own channel (E3-03). First used for guia.la.

## What the owner gets

- An acknowledgement at once, from code. It then turns into the answer.
- Commands answered by code, typed or spoken, in English and Portuguese: overview, needs, next, item N, prs, issues, actions, proof, pause, resume.
- One message per request: why now, what was done, what was checked, the rule that makes it theirs, the recommendation, and buttons.
- An answer in one tap, with undo. Clear words are recorded word for word with no second question (HC12). Unclear words come back as a summary to confirm (HC11). Once the model has replied, words are recorded directly only when they name the item or are an option's own words. A summary about a pull request names its commit.
- New urgent requests at once, outside quiet hours. An overview at 09:00.
- Forwarded messages are not read. The bot says so once per batch and asks for the owner's own words.

## Who decides what

| Part | Decides |
| --- | --- |
| The worker | Writes requests in `asks.toml` (format: `asks.example.toml`) and reads `answers.md` |
| Code (`plugins/factory-channel`) | Which requests are complete and ready, every fact on a card, and what gets recorded |
| The model | Explains, and proposes. It cannot record an unclear answer, approve, merge or run anything |
| The owner | Everything else. An approval counts only as their own comment on GitHub |

A request with a `pr` is held back while its checks fail or run, a review comment is open, or the head differs from `sha`.
What is only missing, such as a senior review, is named on the card. Senior reviews count only from the accounts in `gates.senior_reviewers`.
The same is checked again, on a reading of GitHub at most a minute old, before any answer is recorded. If GitHub does not answer, the last reading counts for five more minutes.

An answer belongs to the exact request it was given to. A request that changes is asked again. Typed or spoken words count only for the wording that was on the screen, as a card or in the list, when they were sent. The list does not count for a request with a `pr`, because it does not show the commit, and it never replaces the wording of a card seen before. Without one, or when the message had to wait for the bot to finish something else, the bot asks for a tap. When the wording changed since, it shows the new card.

In `asks.toml`, one broken entry holds back only itself.

## Install

1. Create a Hermes profile with its own bot token, and set the variables listed in `distribution.yaml`.
2. Run `<hermes venv>/bin/python configure.py ~/.hermes/profiles/<name>`. It keeps a backup of what it replaces.
3. Copy `project.example.toml` to `project.toml` in the profile and fill it in.
4. Run the profile's gateway, and `python3 plugins/factory-channel/notify.py` beside it (Python 3.11 or newer).
5. Tell the worker to write `asks.toml` and read `answers.md` in `project.home`.

Updating from the version of 24 December 2026: requests are named in another way, so one that is answered and still in `asks.toml` is asked once more. Remove settled entries first. An open request that was already sent is sent once more. Restart both the gateway and `notify.py`, so that they agree on the names. A request with a `pr` now needs its `sha`.
That version could keep a password in `relay/bridge.jsonl`. If you ever told it one, change the password and delete that file.

## Tests

```
python3 -m unittest discover -s tests              # needs only Python 3.11
<hermes venv>/bin/python tests/check_buttons.py    # real Telegram library, no network
<hermes venv>/bin/python tests/eval_model.py ~/.hermes/profiles/<name>   # real model, made-up data
```

## Known limits

- A password is recognized by its shape or by the words around it ("the password is ..."). Set secrets on the server, never through the chat: Telegram and Hermes keep their own copies of a message.
- The factory's agents comment on GitHub from the owner's account, so "I posted it" shows that the exact text is there, not who typed it.
- Code cannot know every way to say "not yet". The model's own judgement comes first, and each recorded answer has an Undo button.
- "I posted it" reads the first 100 comments of a pull request or issue, so it does not find a newer one.
- One owner, one project. The worker's state is read from the guia.la relay's log lines (`core.relay`).
- Answers are files, not `decision.recorded` events. Moving to the ledger replaces `record_answer`, `undo` and `load_asks` only.
- Cards are in English. The model answers in the owner's language.
