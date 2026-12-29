//! `factory`: the command-line entry point of the control plane.
//!
//! This spike has the ledger verbs only (part 11). They use the same library a
//! daemon would use: a verb that changes state takes the one-writer lock while it
//! runs, and a verb that only reads opens the ledger read-only.

mod cmd;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use ledger::fake::FakeDestination;
use ledger::fake::SendBehaviour;
use ledger::{
    Actor, Bindings, EffectIntent, Event, EventFilter, IntentKind, Ledger, LedgerError,
    MigrateOutcome, NewIntent, Preconditions, Recheck, SCHEMA_VERSION,
};

#[derive(Parser)]
#[command(
    name = "factory",
    version,
    about = "The software factory control plane (walking skeleton)"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// The ledger: the factory's only source of truth.
    Ledger {
        #[command(subcommand)]
        verb: LedgerVerb,
    },
    /// Walking skeleton: poll for one labelled issue and walk it to a verified PR.
    Run {
        /// The run config (see docs/walking-skeleton-guia-la.md).
        config: PathBuf,
        /// Walk this issue number again from the start, after an attempt that opened no
        /// pull request.
        #[arg(long)]
        retry: Option<u64>,
        /// The policy's builder to use. The strong one is paid for and needs its own
        /// smoke run.
        #[arg(long, value_enum, default_value_t)]
        builder: cmd::run::BuilderArg,
    },
    /// One pass over the factory's open pull requests: read their checks and comments, fix
    /// or explain what is there in at most two rounds each, or ask the owner.
    FollowUp {
        config: PathBuf,
        /// The policy's builder to use.
        #[arg(long, value_enum, default_value_t)]
        builder: cmd::run::BuilderArg,
    },
    /// The runner: every ten minutes, follow up on the open pull requests, then take at most
    /// one labelled issue. An attempt that an outage ended is started again, twice at most.
    Work {
        config: PathBuf,
        /// The policy's builder to use.
        #[arg(long, value_enum, default_value_t)]
        builder: cmd::run::BuilderArg,
        /// One turn, then stop.
        #[arg(long)]
        once: bool,
    },
    /// Run the builder's fixed smoke suite. The walk builds only with an entry that
    /// passed it; the run counts against the evaluation allowance, not an issue.
    Smoke {
        config: PathBuf,
        /// The policy's builder to test. With a source of free models, the default one is
        /// selected first, and only a model that needs it is smoked.
        #[arg(long, value_enum, default_value_t)]
        builder: cmd::run::BuilderArg,
    },
    /// Record the owner's confirmation of the fork settings or of the connected systems.
    Confirm {
        config: PathBuf,
        #[arg(value_enum)]
        what: cmd::run::Confirmation,
        /// The owner's GitHub login, as listed in the policy.
        #[arg(long)]
        by: String,
        /// For `systems`: every system connected to the target repository.
        #[arg(long, value_delimiter = ',')]
        systems: Vec<String>,
    },
    /// Record the owner's hand merge of a skeleton PR, read from GitHub.
    Merged {
        config: PathBuf,
        /// The work item's issue key, as `factory run` printed it.
        issue: String,
        pr: String,
    },
    /// Re-run every recorded decision from the ledger and check it matches.
    Replay { config: PathBuf },
}

#[derive(Subcommand)]
enum LedgerVerb {
    /// Create a ledger, or open an existing one and bring its schema up to date.
    Init { db: PathBuf },
    /// Print the event log, oldest first.
    Events {
        db: PathBuf,
        /// Only events of this kind, for example `intent.sent`.
        #[arg(long)]
        kind: Option<String>,
        /// Only events of this issue, for example `github:luandro/guia-la#152`.
        #[arg(long)]
        issue: Option<String>,
        /// One JSON object per event instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Print the effect intents and their state.
    Intents {
        db: PathBuf,
        /// One JSON object per intent instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Walk one push through a lost reply and a reconciliation that finds the fork
    /// ref unchanged, to the question the owner is asked (part 11, LG8).
    Demo { db: PathBuf },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Run {
            config,
            retry,
            builder,
        } => return cmd::run::run(&config, retry, builder),
        Command::FollowUp { config, builder } => return cmd::run::follow_up(&config, builder),
        Command::Work {
            config,
            builder,
            once,
        } => return cmd::run::work(&config, builder, once),
        Command::Smoke { config, builder } => return cmd::run::smoke(&config, builder),
        Command::Confirm {
            config,
            what,
            by,
            systems,
        } => return cmd::run::confirm(&config, what, &by, systems),
        Command::Merged { config, issue, pr } => return cmd::run::merged(&config, &issue, &pr),
        Command::Replay { config } => return cmd::run::replay(&config),
        Command::Ledger { verb } => match verb {
            LedgerVerb::Init { db } => init(&db),
            LedgerVerb::Events {
                db,
                kind,
                issue,
                json,
            } => events(&db, kind, issue, json),
            LedgerVerb::Intents { db, json } => intents(&db, json),
            LedgerVerb::Demo { db } => demo(&db),
        },
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("factory: {error} [{}]", error.code());
            if error.is_retryable() {
                eprintln!("factory: this can be retried");
            }
            ExitCode::FAILURE
        }
    }
}

fn init(db: &Path) -> Result<(), LedgerError> {
    let existed = db.is_file();
    let (ledger, outcome) = Ledger::init(db)?;
    match (existed, outcome) {
        (false, _) => println!("created {}", db.display()),
        (true, MigrateOutcome::UpToDate) => println!("opened {}", db.display()),
        (true, MigrateOutcome::Migrated { from, to }) => {
            println!("opened {} and migrated schema {from} -> {to}", db.display());
        }
    }
    println!(
        "schema {SCHEMA_VERSION}, {} events",
        ledger.events(EventFilter::all())?.len()
    );
    Ok(())
}

fn events(
    db: &Path,
    kind: Option<String>,
    issue: Option<String>,
    json: bool,
) -> Result<(), LedgerError> {
    let ledger = Ledger::open_readonly(db)?;
    let events = ledger.events(EventFilter {
        kind,
        issue,
        ..EventFilter::all()
    })?;
    if json {
        for event in &events {
            println!("{}", serde_json::to_string(event)?);
        }
    } else {
        for event in &events {
            println!("{}", show_event(event)?);
        }
        println!("{} events", events.len());
    }
    Ok(())
}

fn intents(db: &Path, json: bool) -> Result<(), LedgerError> {
    let ledger = Ledger::open_readonly(db)?;
    let intents = ledger.intents()?;
    if json {
        for intent in &intents {
            println!("{}", serde_json::to_string(intent)?);
        }
    } else {
        println!(
            "{:<10}  {:<15}  {:<8}  {:<30}  DESTINATION REF",
            "STATE", "KIND", "ATTEMPT", "OPERATION"
        );
        for intent in &intents {
            println!("{}", show_intent(intent));
        }
        println!("{} intents", intents.len());
    }
    Ok(())
}

/// One line of the events table. The payload is JSON already, so this cannot fail
/// on what the ledger stored; a failure to serialise it is returned, not printed
/// as an empty payload.
fn show_event(event: &Event) -> Result<String, serde_json::Error> {
    let payload = serde_json::to_string(&event.payload)?;
    Ok(format!(
        "{}.{}  {:<22} {:<7} {:<12} {}",
        event.sequence,
        event.ordinal,
        event.kind,
        event.actor.kind.as_str(),
        event.actor.id,
        payload
    ))
}

fn show_intent(intent: &EffectIntent) -> String {
    format!(
        "{:<10}  {:<15}  {:<8}  {:<30}  {}",
        intent.state.as_str(),
        intent.kind.as_str(),
        intent.attempt,
        intent.operation_id,
        intent.destination_ref.as_deref().unwrap_or("-")
    )
}

/// The demo's operation, so that running the demo twice on one ledger is noticed.
const OPERATION: &str = "push:luandro/guia-la:fix-42";

fn demo(db: &Path) -> Result<(), LedgerError> {
    let (mut ledger, _) = Ledger::init(db)?;
    if let [planned] = ledger.attempts(OPERATION)?.as_slice() {
        println!(
            "This demo already ran on {}: its push is {}.",
            db.display(),
            planned.state
        );
        println!("Run it on a new database to see the walk again.");
        return Ok(());
    }
    println!("One push whose outcome is lost, a reconciliation that cannot find it, and an owner");
    println!("who is asked.");

    // 1. Intent before the effect.
    let push = ledger.plan_intent(new_push())?;
    println!();
    println!("1. The push is written as an intent before anything is called.");
    println!("   {}", show_intent(&push));

    // 2. Sent; the call is lost before it reaches GitHub.
    //    A stand-in for GitHub: the request never arrives, so the fork ref stays where
    //    it was, and the caller gets no answer.
    let github = FakeDestination::new().script([SendBehaviour::NeverArrive]);
    println!();
    println!("2. The recheck passes, `sent` is committed, the call is made. The connection");
    println!("   drops before the request reaches GitHub, so nobody can tell whether the");
    println!("   push arrived.");
    let passed = |_: &EffectIntent| Recheck::Passed {
        rule: "B8".to_owned(),
    };
    match ledger.send(push.effect_id, &github, passed) {
        Err(error @ LedgerError::OutcomeUnknown { .. }) => {
            println!("   {error} [{}]", error.code())
        }
        Err(error) => return Err(error),
        Ok(_) => unreachable!("a lost answer is never a report"),
    }
    println!(
        "   The intent is {}. It is not failed, and it is not safe to retry.",
        ledger.intent(push.effect_id)?.state
    );

    // 3. Recovery, as after a restart: ask the destination before anything is retried.
    let recovery = ledger.recover(&github)?;
    println!();
    println!("3. Recovery asks the destination about the unknown effect before anything is");
    println!("   retried. The fork ref is unchanged: GitHub answers that the push is not");
    println!("   there.");
    for asked in &recovery.reconciled {
        println!(
            "   The intent is {}. The ledger does not guess either way.",
            asked.state
        );
    }

    // 4. The owner is asked: the question itself is a record in the ledger.
    println!();
    println!("4. The owner is asked. The question is a record in the ledger, and nothing else");
    println!("   happens until it is answered:");
    for request in ledger.open_owner_requests()? {
        let Some(question) = request.payload["question"].as_str() else {
            return Err(LedgerError::Internal {
                detail: "an owner request without a question",
            });
        };
        println!("   OWNER ASKED: {question}");
    }
    println!("   The push will not be sent again, and the operation will not be retried,");
    println!("   until the owner approves it.");

    // 5. Nothing moves without the owner.
    println!();
    println!("5. So both ways of moving on are refused:");
    let retry = ledger.plan_intent(NewIntent {
        retry_of: Some(push.effect_id),
        ..new_push()
    });
    report_refusal("   a new attempt of the push", retry.map(|_| ()));
    let resend = ledger.resend_reconciled(
        push.effect_id,
        &github,
        ledger::OwnerApproval {
            who: String::new(),
            reference: String::new(),
        },
        passed,
    );
    report_refusal(
        "   a resend of the same push without an approval",
        resend.map(|_| ()),
    );
    println!(
        "   GitHub was called {} time(s) in total.",
        github.send_calls()
    );
    println!();
    println!(
        "Run `factory ledger events {}` and `factory ledger intents {}` to see the record.",
        db.display(),
        db.display()
    );
    Ok(())
}

fn new_push() -> NewIntent {
    NewIntent {
        operation_id: OPERATION.to_owned(),
        kind: IntentKind::CandidatePush,
        bindings: Bindings {
            candidate_commit: "0f3a5c7d9b1e3f5a7c9d1b3e5f7a9c1d3e5f7a9b".to_owned(),
            base_commit: "1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e".to_owned(),
            spec_hash: "9d8c7b6a5f4e3d2c1b0a99887766554433221100aabbccddeeff00112233445566"
                .to_owned(),
            policy_version: "2026.12.01".to_owned(),
            grant: "grant-demo".to_owned(),
        },
        preconditions: Preconditions::none(),
        retry_of: None,
        issue: Some("42".to_owned()),
        task: Some("task-7".to_owned()),
        actor: Actor::rule("B8"),
    }
}

fn report_refusal(what: &str, result: Result<(), LedgerError>) {
    match result {
        Ok(()) => println!("{what}: went through"),
        Err(error) => println!("{what} was refused: {error} [{}]", error.code()),
    }
}
