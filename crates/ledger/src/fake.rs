//! An in-memory [`Destination`] for tests and the demo. It stands where GitHub would
//! be: it keeps what it applied, and can be told to misbehave.
//!
//! Like GitHub, it does not deduplicate: an intent that is sent twice is applied
//! twice. [`dedupe`](FakeDestination::dedupe) turns that on, for a destination that
//! does take an idempotency key.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

use crate::destination::{Check, Destination, Recheck, Sent};
use crate::intent::EffectIntent;

/// How the next `send` behaves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendBehaviour {
    /// Apply the effect and answer with its reference.
    Apply,
    /// Apply the effect and answer with this reference instead.
    ApplyAs(String),
    /// Refuse: the effect does not happen.
    Reject(String),
    /// Apply the effect, then lose the answer. The effect happened; the caller
    /// cannot know.
    LoseReply,
    /// Lose the connection before anything is applied. The effect did not happen;
    /// the caller cannot know.
    NeverArrive,
}

#[derive(Default)]
pub struct FakeDestination {
    main_head: RefCell<Option<String>>,
    /// What the destination applied, in order: `(idempotency key, reference)`. Not
    /// a map: the same key can be in it more than once.
    applied: RefCell<Vec<(String, String)>>,
    send_calls: Cell<u32>,
    /// Behaviours for upcoming sends, in order. The last one repeats.
    script: RefCell<VecDeque<SendBehaviour>>,
    unreadable: Cell<bool>,
    inconclusive: Cell<bool>,
    /// The destination cannot see what it applied when asked (`check` says not found).
    blind: Cell<bool>,
    dedupes: Cell<bool>,
    /// Run at the moment a send arrives, before it is applied.
    on_send: RefCell<Vec<SendHook>>,
}

/// A hook the destination runs when a send arrives.
type SendHook = Box<dyn FnOnce(&EffectIntent)>;

impl FakeDestination {
    pub fn new() -> Self {
        Self::default()
    }

    /// A destination whose durable state is known, for example after the process
    /// that talked to it crashed: `applied` is what it already holds.
    pub fn with_applied(applied: impl IntoIterator<Item = (String, String)>) -> Self {
        let mut applied: Vec<(String, String)> = applied.into_iter().collect();
        applied.sort();
        Self {
            applied: RefCell::new(applied),
            ..Self::default()
        }
    }

    pub fn with_main_head(commit: &str) -> Self {
        Self {
            main_head: RefCell::new(Some(commit.to_owned())),
            ..Self::default()
        }
    }

    /// Queue what the next sends do.
    pub fn script(self, behaviours: impl IntoIterator<Item = SendBehaviour>) -> Self {
        self.script.borrow_mut().extend(behaviours);
        self
    }

    /// `check` cannot answer: the destination cannot be read.
    pub fn unreadable(self) -> Self {
        self.unreadable.set(true);
        self
    }

    /// `check` answers, but not the question: the destination cannot tell whether
    /// it has the operation.
    pub fn inconclusive(self) -> Self {
        self.inconclusive.set(true);
        self
    }

    /// `check` says not found even for effects this destination applied.
    pub fn blind(self) -> Self {
        self.blind.set(true);
        self
    }

    /// Apply an idempotency key once, however many times it arrives: a destination
    /// that takes an idempotency key. Off by default, because GitHub takes none.
    pub fn dedupe(self) -> Self {
        self.dedupes.set(true);
        self
    }

    /// Run `hook` when the next send arrives, before it is applied.
    pub fn on_send(self, hook: impl FnOnce(&EffectIntent) + 'static) -> Self {
        self.on_send.borrow_mut().push(Box::new(hook));
        self
    }

    /// The branch main points at now.
    pub fn move_main(&self, commit: &str) {
        *self.main_head.borrow_mut() = Some(commit.to_owned());
    }

    /// How many times `send` was called.
    pub fn send_calls(&self) -> u32 {
        self.send_calls.get()
    }

    /// What the destination holds: `(idempotency key, reference)`, sorted. A key
    /// that was applied twice is in it twice.
    pub fn applied(&self) -> Vec<(String, String)> {
        let mut applied = self.applied.borrow().clone();
        applied.sort();
        applied
    }

    /// A recheck that verifies the intent's precondition against this destination.
    /// The rule that answers is named `rule`.
    pub fn recheck(&self, rule: &str, intent: &EffectIntent) -> Recheck {
        let expected = intent.preconditions.main_is_at.clone();
        let passed = |rule: &str| Recheck::Passed {
            rule: rule.to_owned(),
        };
        match self.main_head.borrow().clone() {
            Some(actual) if expected.as_ref().is_none_or(|expected| expected == &actual) => {
                passed(rule)
            }
            Some(actual) => Recheck::Failed {
                rule: rule.to_owned(),
                reason: format!(
                    "main moved: expected {}, found {actual}",
                    expected.unwrap_or_default()
                ),
            },
            None => Recheck::Failed {
                rule: rule.to_owned(),
                reason: "main could not be read".to_owned(),
            },
        }
    }

    /// The reference under which this destination first applied `key`, if it did.
    fn reference_for(&self, key: &str) -> Option<String> {
        self.applied
            .borrow()
            .iter()
            .find(|(applied, _)| applied == key)
            .map(|(_, reference)| reference.clone())
    }
}

impl Destination for FakeDestination {
    fn check(&self, intent: &EffectIntent) -> Check {
        if self.unreadable.get() {
            return Check::Unreadable("503 Service Unavailable".to_owned());
        }
        if self.blind.get() {
            return Check::NotFound;
        }
        if self.inconclusive.get() {
            return Check::Inconclusive(
                "the listing of what the destination holds was cut off after its first page"
                    .to_owned(),
            );
        }
        match self.reference_for(&intent.idempotency_key) {
            Some(reference) => Check::Found(reference),
            None => Check::NotFound,
        }
    }

    fn send(&self, intent: &EffectIntent) -> Sent {
        self.send_calls.set(self.send_calls.get() + 1);
        for hook in self.on_send.borrow_mut().drain(..) {
            hook(intent);
        }
        let behaviour = self
            .script
            .borrow_mut()
            .pop_front()
            .unwrap_or(SendBehaviour::Apply);
        // Read before `apply` takes the only mutable borrow of what was applied.
        let already = self
            .dedupes
            .get()
            .then(|| self.reference_for(&intent.idempotency_key))
            .flatten();
        let apply = |applied: &mut Vec<(String, String)>| {
            // A resend is applied again: nothing at this destination remembers the
            // key, unless `dedupe` was asked for.
            if let Some(reference) = already.clone() {
                return reference;
            }
            let reference = format!("ref-{}", applied.len() + 1);
            applied.push((intent.idempotency_key.clone(), reference.clone()));
            reference
        };
        match behaviour {
            SendBehaviour::Apply => Sent::Applied {
                destination_ref: Some(apply(&mut self.applied.borrow_mut())),
            },
            SendBehaviour::ApplyAs(destination_ref) => {
                apply(&mut self.applied.borrow_mut());
                Sent::Applied {
                    destination_ref: Some(destination_ref),
                }
            }
            SendBehaviour::Reject(reason) => Sent::DefiniteFailure(reason),
            SendBehaviour::LoseReply => {
                let _reference = apply(&mut self.applied.borrow_mut());
                Sent::Unknown("connection reset before the answer arrived".to_owned())
            }
            SendBehaviour::NeverArrive => {
                Sent::Unknown("connection reset: unknown whether the request arrived".to_owned())
            }
        }
    }
}
