# M0-01 Ledger Core Spike

Status: spike on branch `m0-ledger-spike` in `transistir/factory-runtime`.
Existing Python files (`work_ledger.py`, `runtime_state.py`, etc.) are untouched.

## What this is

A minimal Rust implementation of the M0-01 ledger core targeting
`spec/11-ledger.md` ("11 Ledger") from software-factory spec PR #12 at commit
`64b041d`, structured as a Cargo workspace at the repository root:

- `crates/ledger` (package `factory-ledger`, library `ledger`) — SQLite in WAL
  mode with `synchronous=FULL`, one-writer exclusive lock
  (`<db>.writer.lock`), versioned embedded SQL migrations with newer-schema
  refusal (`PRAGMA user_version`), append-only `events` table enforced by
  SQLite triggers (refusing `UPDATE`, `DELETE`, and `INSERT OR REPLACE` onto
  an occupied slot; ignoring duplicate `event_id`s), the part 11 event
  envelope, secret/token-like string refusal before write, task owner fences,
  decision snapshot hashing and replay check, effect intents across the eight
  part 11 states (`held`, `authorized`, `sent`, `done`, `failed`, `unknown`,
  `reconciled`, `cancelled`; `done`, `failed`, and `cancelled` are final) with
  state-machine validation in both Rust and SQLite triggers, a trigger that
  refuses an intent state change which does not advance `updated_seq` to a
  commit holding an event (so raw SQL cannot change a state without an
  event), crash recovery, owner decline, and destination reconciliation behind
  the `Destination` trait (with an in-memory `FakeDestination` that, like
  GitHub, does not deduplicate).
- `crates/factory-cli` (binary `factory`) — CLI verbs for inspecting and
  exercising the ledger: `init`, `events`, `intents`, and `demo`.

When the ledger cannot settle an effect from the destination, the owner is
asked. That is a record, not a flag: a `human_decision.requested` event holding
the question, the intent and the operation. Both resend approvals and declines
(`Ledger::decline`) are accepted only from the owner the ledger was opened with
(`Ledger::open_with_owner`).

Dependencies are restricted to `rusqlite` (`bundled`), `serde`, `serde_json`,
`thiserror`, `uuid`, `time`, `clap`, and `tempfile` (dev-dependency).

## How to run tests and the demo

All commands run from the workspace root.

```bash
# Formatting, lint, and full test suite
# (unit, the LG1-LG16 fixture tests, crash, trigger and CLI tests)
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Run the CLI verbs:

```bash
# Create or open a ledger
cargo run --bin factory -- ledger init /tmp/factory-spike.db

# Run the demo (plans a push whose call never reaches GitHub -> unknown,
# reconciles on the unchanged fork ref -> reconciled, prints the question the
# owner is asked, and shows both a retry and an unapproved resend refused)
cargo run --bin factory -- ledger demo /tmp/factory-demo.db

# Inspect recorded events and intents (add --json for JSONL)
cargo run --bin factory -- ledger events /tmp/factory-demo.db
cargo run --bin factory -- ledger events /tmp/factory-demo.db --kind human_decision.requested
cargo run --bin factory -- ledger intents /tmp/factory-demo.db
```

## Fixtures and test coverage

### Acceptance fixtures (`crates/ledger/tests/fixtures.rs`, 16 tests)

Fourteen of the sixteen fixtures pass outright. `LG2` and `LG4` are **partial**:
each covers the ledger half of its fixture, and the other half belongs to a
later milestone (`LG2`: state-file export, M1-06; `LG4`: the `next_action`
router, M0-02).

| Id | Status | Test | Notes |
| --- | --- | --- | --- |
| `LG1` | Pass | `lg1_crash_after_push_intent_before_outcome` | Real child process killed with `SIGKILL` after `Destination::send` applied the push and before the outcome is recorded; reopen + `recover()` settles to `done` with zero second push. |
| `LG2` | **Partial** | `lg2_label_change_by_a_person_is_recorded_as_an_input_event` | The ledger half only: records the label change as an input event and verifies a read-only reopen sees it. The second half, "state files re-exported", is **not built**: state-file export is M1-06. |
| `LG3` | Pass | `lg3_stale_worker_write_after_its_fence_changed_is_refused` | Fence change refuses stale writes (`STALE_FENCE`) without consuming a sequence and accepts the new owner's writes. |
| `LG4` | Partial (ledger half) | `lg4_replaying_a_decision_from_its_snapshot_hash_gives_the_same_action_and_rule` | Stores canonical inputs, SHA-256 snapshot hash, and decision; verifies replay from hash alone and mismatch detection (`REPLAY_MISMATCH`) against a pure stand-in `next_action`. Real router crate is M0-02. |
| `LG5` | Pass | `lg5_model_output_with_a_token_like_string_is_never_stored` | Refuses event (`SECRET_DETECTED`) without echoing the token and verifies zero matching bytes in every database file (including `-wal`). |
| `LG6` | Pass | `lg6_newer_schema_is_refused_and_nothing_is_written` | Refuses `open`, `open_readonly`, and `init` with `SCHEMA_TOO_NEW`. "Nothing written" is proved on bytes: the ledger is first taken out of WAL mode and the writer lock file removed, then the file list and every byte are compared before and after. The schema check runs before the lock and before any pragma; a lock or a pragma moved ahead of it fails this test. |
| `LG7` | Pass | `lg7_merge_recheck_finds_main_moved_holds_the_intent` | Failed recheck holds the merge intent; restart + `recover()` leaves it `held` and sends nothing; direct `mark_sent` is refused; passing fresh recheck sends it once. |
| `LG8` | Pass | `lg8_push_not_found_is_reconciled_and_resent_once_the_owner_approves` | Push outcome unknown, reconciliation finds the fork ref unchanged: `reconciled`, with a `human_decision.requested` event written in the same commit. Without the owner: `RETRY_BLOCKED`, `APPROVAL_REQUIRED`. On the owner's approval, the destination is read first, a fresh recheck authorizes the resend, `mark_sent` consumes the approval (later events do not carry it), and the push is resent as the same intent with the same key (`times_sent` 2, two calls to the destination, one push at the fork). |
| `LG9` | Pass | `lg9_comment_refused_with_422_fails_and_a_retry_is_a_new_linked_intent` | A comment on issue 42 for task `T7`; GitHub answers 422: intent `failed`. The retry is a new intent linked by `retry_of`, keyed by that operation and attempt 2 (`<operation>#2`), with `retry_of` and the key in the same commit as the intent. |
| `LG10` | Pass | `lg10_comment_found_on_the_issue_is_done_and_nothing_is_resent` | Comment outcome unknown; reconciliation finds the comment on the issue: `done` with the destination's own id. One send, one comment on the issue, before and after a restart, and no question put to the owner. |
| `LG11` | Pass | `lg11_retry_is_refused_while_attempt_1_is_reconciled_and_waiting_for_the_owner` | Attempt 1 is `reconciled` with an open question to the owner. A retry is refused (`RETRY_BLOCKED`) and so is a fresh plan of the operation (`OPERATION_EXISTS`); one intent and one send, before and after a restart. |
| `LG12` | Pass | `lg12_unreadable_destination_leaves_the_intent_unknown_and_asks_the_owner_once` | Destination cannot be read during reconciliation: intent stays `unknown`, owner is asked once (`asks: "check"`), repeated recovery does not ask again, and once the destination is readable its answer settles the intent to `done`. |
| `LG13` | Pass | `lg13_lost_reply_is_unknown_never_failed_and_blocks_a_retry` | Lost reply moves intent to `unknown` (`EFFECT_OUTCOME_UNKNOWN`), never `failed`; guessed outcomes and retries (`RETRY_BLOCKED`) are refused until reconciliation reads the destination. |
| `LG14` | Pass | `lg14_owner_decline_cancels` | Owner declines an `unknown` or `reconciled` intent (including one holding a kept resend approval): moves to final `cancelled`, clears any kept approval, closes open questions, stops recovery reads, refuses further transitions, and enforces owner verification. A later attempt after a sent-then-cancelled intent is refused for a rule and accepted for the owner. |
| `LG15` | Pass | `lg15_retry_of_must_name_latest_attempt` | `retry_of` must name the latest attempt of the operation, which must be `failed` or `cancelled`; stale `retry_of` and any operation with a `done` (or non-final) attempt are refused (`RETRY_BLOCKED`). |
| `LG16` | Pass | `lg16_unreadable_destination_keeps_approved_resend_reconciled` | Owner approves a resend while the destination is unreadable: `resend_reconciled` reads first, keeps the intent `reconciled` with `resend_approval` intact, records an `intent.reconciled` event, skips recheck and sends nothing; once readable, `Found` moves straight to `done` without resending and `NotFound` runs recheck then sends. |

### Additional tests

None of these is a fixture; they cover what one fixture cannot.

Total test count: **61 tests** (`42` in `fixtures.rs`, `16` unit tests in
`crates/ledger/src/`, `3` CLI integration tests in
`crates/factory-cli/tests/cli.rs`).

- **Reconciliation, resend and the owner (`fixtures.rs`, 8 tests):** a resend whose fresh recheck fails stays `reconciled` (not `held`), voids the approval, and asks the owner again until a fresh approval and passing recheck authorize it; `mark_sent` consumes the resend approval in the same transaction so later events (`intent.unknown`, `intent.reconciled`, `intent.done`) never carry it and another resend needs a fresh approval; restart `recover()` moves an `authorized` resend back to `reconciled` with its approval voided and asks the owner again while leaving `held` for never-sent intents; **the honest result of a resend**: GitHub takes no idempotency key, so the ledger sends once per approval and a resend after a "not found" that had actually landed applies the effect twice (asserted on the call count and on what the destination holds, not on dedupe); a destination that does take a key applies it once (`FakeDestination::dedupe`); only the owner can approve a resend (`APPROVER_NOT_OWNER`, `OWNER_NOT_CONFIGURED`, `APPROVAL_REQUIRED`, exact match, a token-like approver left out of the message); a new attempt comes only after a final `failed`/`cancelled` latest attempt (`UNIQUE (operation_id, attempt)` is `IDEMPOTENCY_CONFLICT`); each answer a destination can give (`Found`, `NotFound`, `Inconclusive`, `Unreadable`) and where it leaves the intent.
- **Crash tests (`fixtures.rs`, 5 tests):** real `SIGKILL` child-process crashes after planning, after `authorize` (proving authorization does not survive restart), after `sent` before the destination call, inside an uncommitted transaction that moved the intent's state, and mid-transaction after spilling >1 MB of uncommitted pages into the `-wal` file.
- **Transactions (`fixtures.rs`, 1 test):** without a crash, a transaction that fails keeps nothing and consumes no sequence; an event delivered twice is stored once.
- **Database and invariant tests (`fixtures.rs`, 12 tests):** append-only triggers (`UPDATE`, `DELETE`, `INSERT OR REPLACE`) across `events`, `commits`, `snapshots`, `decisions`, and `effect_intents`; exhaustive 8x8 verification (56 ordered pairs) that the SQLite transition trigger matches `IntentState::can_go`, taking every legal edge by raw SQL on a commit with an event; raw SQL cannot change an intent's state without advancing `updated_seq` to an existing commit that holds an event (`UNRECORDED_STATE_CHANGE`); event-log-to-intents projection consistency, with questions to the owner on record; one-writer lock and non-blocking read-only handles; full envelope verification; unknown event `schema_version` refusal; `sent` committed to disk before `Destination::send` runs; `0700`/`0600` permissions; read-only refusal of unmigrated older schemas; omission of token-like text from destination answers and from the `EFFECT_OUTCOME_UNKNOWN` error without stranding `done` outcomes; continuing `recover()` when one intent fails to reconcile.
- **Unit tests (`crates/ledger/src/`, 16 tests):** `PRAGMA synchronous` read on the writer connection is `FULL` (2), before and after commits and after a reopen; the owner is configured or refused, never empty; SHA-256 NIST vectors; intent state transition matrix; secret-shape detector, and outside text left out whole when token-like; the writer lock maps only a taken lock to `WRITER_LOCKED`; migration dry-run and failed-migration rollback; trigger refusals and `UNIQUE` violations mapped to typed errors with stable codes; error code and retryability mapping.
- **CLI integration tests (`crates/factory-cli/tests/cli.rs`, 3 tests):** `init`/`events`/`intents` (table and `--json`), `demo` end-to-end (one story, the one of `LG8`; the question it prints is the one on record) and idempotence on rerun, and `SCHEMA_TOO_NEW` exit code and stderr output.

## What is NOT done

- **Read window:** no read-window deadline tracking or end-of-window transition telling the owner to check the destination by hand (for `unknown` or approved `reconciled` intents whose destination stays unreadable).
- **Settle delay:** `reconcile` reads the destination immediately rather than waiting a settle delay after an intent becomes `unknown`.
- **Backoff:** no retry scheduler or exponential backoff loop for repeated destination reads when `Destination::check` returns `Check::Unreadable` (documented as a `TODO` in `resend_reconciled`).
- **Owner fresh-read request:** no API yet for the owner to request one more read window after a read window ends (`unknown` or `reconciled` -> fresh reads).
- **Maestro attempt counting:** resends and new attempts are not yet counted against an issue's Maestro attempt budget (part 14).
- **Single-transaction initial authorization:** new intents currently start in `held` (`plan_intent`) and move to `authorized` in a second transaction (`authorize`), instead of writing the decision and an `authorized` intent in one transaction when the initial permit recheck passes.
- **Control-plane drop and post-cancel rules:** the state table and SQL trigger allow `held -> cancelled` and `authorized -> cancelled`, but there is no control-plane drop helper yet. `plan_intent` does enforce the owner's explicit request for a new attempt after a cancelled intent that had been sent (`times_sent > 0`). Recording a late destination read that finds the effect after `cancelled` as an informational event is not implemented yet.
- **Permit gate and pre-effect recheck implementation (M0-05):** `Ledger::authorize`, `send`, and `resend_reconciled` accept a recheck callback (`FnOnce(&EffectIntent) -> Recheck`); the real permit gate that checks policy, grants (including resend grant consumption and expiry), and repository state is not implemented.
- **Policy file and schema validation (M0-03):** `policy_version` is recorded as an opaque string on events and intent bindings. No TOML policy file or JSON Schema validator exists here.
- **Backups and restore drills (M2-15):** No SQLite online backup API runner, restic encryption, Cloudflare R2 upload, or restore-and-reconcile drill. `schema::pending` supports a dry-run check, but is not wired to a backup-first migration CLI.
- **External views and state-file exports (M1-06 / M1-04):** No read-only JSON/HTML exports for Kanban or the factory map, no GitHub label sync, and no lane plan file writer (hence `LG2` only covers the ledger recording half).
- **Real destination adapters:** No GitHub or Sentry HTTP clients; only the `Destination` trait and `FakeDestination`. In particular nothing maps a real GitHub answer to `Check::Inconclusive`.
- **Human decision channels:** `human_decision.requested` records that the owner is asked, resend approval is recorded on `intent.authorized`/`intent.reconciled` and consumed on `intent.sent`, and owner decline is recorded on `intent.cancelled` (`Ledger::decline`). There is no separate `human_decision.answered` record and no channel that actually delivers questions to the person (a digest, a message). The owner's id is configuration given when the ledger is opened, not a record in the ledger.
- **Remaining part 11 core records:** Work items/issues, obligations, attempts, grants, file claims/lanes, `WorkSpec`, route decisions, evidence manifests, automation authority, and issue budgets / reserve-before-spend are not modeled yet.
- **Pure `next_action` router and replay CLI (M0-02):** Only snapshot storage and `Ledger::replay(hash, fn)` exist.
- **Operational tooling:** Control-plane daemon, `factory doctor` permission audit, `factory stop`/`resume`, migration handover from `work_ledger.py` (M2-16), and external transcript storage with 90-day retention expiry.

The schema version is still 1: the spike has no database to migrate, so `MIGRATION_001` was edited in place. Once this merges, any schema change needs a new migration. A ledger
file created by an earlier build of the spike opens without the
`effect_intents_state_needs_event` trigger; recreate it.

## Where the specification is unclear

Each item below is a place where `spec/11-ledger.md` is ambiguous or incomplete
for implementation. Rather than silently guessing, each spike choice is recorded
here so it can be resolved in a spec PR.

1. **Remaining state-machine details after spec PR #12 (`64b041d`).**
   PR #12 defines the full eight-state transition table (`held`, `authorized`,
   `sent`, `done`, `failed`, `unknown`, `reconciled`, `cancelled`), pre-resend
   reads, approval consumption on `sent`, approval voiding on failed resend
   rechecks, and owner decline to `cancelled`. Two minor points remain:
   - *`authorized` across a crash/restart:* PR #12 specifies that a failed
     recheck moves a never-sent `authorized` intent to `held` and an
     `authorized` resend back to `reconciled` (voiding the approval and asking
     the owner again), without explicitly naming restart recovery for
     `authorized`. *Spike choice:* `recover()` treats restart as invalidating
     authorization the same way — never-sent `authorized -> held`, resend
     `authorized -> reconciled` with approval voided and a fresh owner question.
   - *Initial state vs. one-transaction decision + authorize:* PR #12 writes a
     new intent as `authorized` in the decision transaction when the permit
     recheck passes (or `held` when it fails). *Spike choice:* `plan_intent`
     still inserts `held` and `authorize` runs the recheck in a separate step
     (listed under "What is NOT done").

2. **`operation_id` and `idempotency_key` string formats.**
   Part 11 now says the key is derived from `operation_id` and `attempt`, and
   that GitHub takes none. It gives no canonical `operation_id` format for
   each effect kind, nor the key's exact string.
   *Spike choice:* the caller supplies `operation_id` (for example
   `push:<repo>:<branch>`), and `idempotency_key = "<operation_id>#<attempt>"`,
   unique on its own and with `UNIQUE (operation_id, attempt)`.

3. **What the owner is asked when the destination cannot be read, and how an
   answer is recorded.**
   Part 11 says "A destination that cannot be read leaves the intent unknown,
   and the owner is asked", and that only the destination's answer moves an
   intent to `done` or `failed`. It does not say what the owner is asked, nor
   how what they find gets back into the ledger.
   *Spike choice:* the question is recorded (`asks: "check"`) and nothing else
   changes: the intent stays `unknown` until a reconciliation can read the
   destination. There is no call that records the owner's findings.

4. **Who the owner is.**
   Part 11 says "the owner is asked" and "on the owner's approval" without
   saying where the owner's identity comes from or how an approval is
   authenticated.
   *Spike choice:* an owner id is configuration, given when the ledger is
   opened (`Ledger::open_with_owner`, `init_with_owner`). `OwnerApproval.who`
   must equal it exactly; anybody else is `APPROVER_NOT_OWNER`, and a ledger
   opened without an owner accepts nobody's (`OWNER_NOT_CONFIGURED`). The
   `reference` on an approval names the message it came from; nothing checks
   that message.

5. **When a question is asked again.**
   Part 11's Human decision record is "reused instead of asking again", without
   saying what counts as the same question.
   *Spike choice:* asked once per unresolved outcome. A question is open from
   the commit that put the intent in the state it is about until the intent's
   state changes again (`Ledger::open_owner_requests`); recovery on a
   destination that stays unreadable does not ask a second time.

6. **Which destination conditions are "the read cannot tell".**
   Part 11 has "not found, or the read cannot tell", without saying which
   GitHub answers cannot tell (an incomplete listing, an eventual-consistency
   window).
   *Spike choice:* `Check::Inconclusive` is the adapter's to decide; the spike
   only tests it through the fake.

7. **Event `actor` representation and control-plane housekeeping actors.**
   Part 11 says `actor (rule, model, person)` without specifying its wire shape
   or what actor records system actions (schema migrations, marking `sent`,
   recording destination responses, crash recovery, reconciliation).
   *Spike choice:* `{ kind, id }` with `kind` in `rule | model | person | system`
   (adding `system` for control-plane actors such as `ledger`, `effects`,
   `recover`, `reconcile`).

8. **Event `cost` column inconsistency inside part 11.**
   The "Core records" table lists `cost` on Event, while "Storage details ->
   Event envelope" omits `cost`.
   *Spike choice:* implemented the "Event envelope" field list verbatim; cost
   can live in `payload` until the two sections are reconciled.

9. **Database `schema_version` vs. event `schema_version`.**
   Part 11 requires refusing both a database with a newer schema and an event
   with an unknown `schema_version`, without saying whether they share one
   version number or how older event envelope versions are handled once a
   version 2 exists.
   *Spike choice:* `PRAGMA user_version` (`SCHEMA_VERSION = 1`) for the database
   and `EVENT_SCHEMA_VERSION = 1` checked on every appended event; read-only
   opens refuse both newer (`SCHEMA_TOO_NEW`) and unmigrated older
   (`SCHEMA_TOO_OLD`) databases.

10. **Sequence numbering for rolled-back and duplicate-only transactions.**
    Part 11 defines `sequence` as "the committed transaction" and says duplicate
    `event_id`s are ignored, without saying whether sequence gaps are permitted
    or whether a transaction whose events are all duplicates allocates a
    sequence.
    *Spike choice:* allocate `sequence = MAX(sequence) + 1` lazily on the first
    non-duplicate event stored in a transaction, so failed or duplicate-only
    transactions consume no sequence.

11. **Duplicate `event_id` with a different payload.**
    Part 11 says "Duplicate event ids are ignored", without saying whether a
    duplicate `event_id` carrying a *different* payload should still be ignored
    or treated as a conflict/error.
    *Spike choice:* ignored unconditionally by both the library and the SQLite
    `BEFORE INSERT` trigger (`RAISE(IGNORE)`), never overwriting the stored row.

12. **Definition of "token-like string" (LG5) and reject vs. redact behavior.**
    Part 11 says "secrets never enter the ledger" and LG5 says a token-like
    string in model output is "never stored in the ledger", without specifying
    which patterns count or whether to reject the write or redact the field.
    *Spike choice:* reject the entire event (`SECRET_DETECTED`, failing the
    transaction without echoing the value) using prefix (`ghp_`, `github_pat_`,
    `sk-`, `sk-ant-`, `xox*`, `glpat-`, `npm_`, `hf_`, `AKIA`/`ASIA`, `AIza`),
    JWT, PEM private key, `Bearer`, secret-labelled assignment, and 32+ char
    mixed-case-with-digits rules. Exception: for text from outside the ledger
    (a destination's own id, the reason it gives, the reason in the
    `EFFECT_OUTCOME_UNKNOWN` error, the id of a refused approver), token-like
    text is replaced by a marker rather than the write refused, because
    refusing to record a `done` outcome would leave an applied effect stuck in
    `unknown`.

13. **Full diagnostic code list and wire structure.**
    Part 11 names three codes (`AUTH_REVISION_MISMATCH`,
    `EGRESS_DATA_CLASS_DENIED`, `EFFECT_OUTCOME_UNKNOWN`) and lists fields
    (code, entity, field, safe detail, retryable, evidence reference), without
    defining the ledger's own codes or a JSON diagnostic schema.
    *Spike choice:* kept `EFFECT_OUTCOME_UNKNOWN` verbatim, added
    `SCREAMING_SNAKE_CASE` codes on `LedgerError::code()` plus `is_retryable()`
    (`IDEMPOTENCY_CONFLICT`, `APPROVER_NOT_OWNER`, `OWNER_NOT_CONFIGURED` and
    `UNRECORDED_STATE_CHANGE` among them), and deferred a shared JSON
    diagnostic struct to the contracts crate.

14. **`synchronous=FULL` scope.**
    Part 11 says "`synchronous=FULL` for commits that authorize a dispatch or an
    effect", leaving the synchronous mode for other commits unstated.
    *Spike choice:* `PRAGMA synchronous = FULL` for every writer commit.

15. **One-writer lock mechanism.**
    Part 11 says the control-plane daemon holds an exclusive lock and CLI
    writes go through the same path, without specifying IPC vs. filesystem lock.
    *Spike choice:* non-blocking OS file lock (`File::try_lock`) on
    `<db>.writer.lock` (`0600`), released automatically on process exit/crash;
    read-only handles take no lock. Only a taken lock is `WRITER_LOCKED`; any
    other failure is an I/O error.

16. **`bindings` and `preconditions` schema per intent kind.**
    Part 11 gives prose examples ("candidate commit, base commit, spec hash,
    policy version, and the grant it uses"; "for example 'main is still at this
    commit'") rather than per-kind schemas (for example, `comment` or `label`
    effects may not have a candidate commit or main-head precondition).
    *Spike choice:* fixed `Bindings` struct with all five string fields and
    `Preconditions { main_is_at: Option<String> }`, stored as JSON and protected
    by an immutability trigger.

17. **Snapshot hash algorithm and canonicalization (LG4).**
    Part 11 does not specify the hash algorithm or JSON canonicalization used
    for the inputs snapshot hash.
    *Spike choice:* SHA-256 over compact `serde_json` output (object keys sorted
    via `BTreeMap`).

18. **Retention expiry exception to append-only.**
    Part 11 forbids rewriting or deleting history "except retention expiry,
    itself recorded", while also saying "events and decisions forever; model
    transcripts 90 days".
    *Spike choice:* strict append-only triggers on `commits`, `events`,
    `snapshots`, `decisions`, and `NO DELETE` on `effect_intents`; external
    transcript storage and retention expiry are out of scope for this spike.
