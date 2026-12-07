//! Bombadil-style temporal logic properties (`always`, `eventually`, `always_implies`,
//! `always_leads_to`, `always_transition`) evaluated over a Rune UI exploration trace.

use std::fmt;

use crate::action::Step;
use crate::snapshot::Snapshot;

/// Result of checking a state predicate at a single point in a trace.
pub type CheckResult = Result<(), String>;

/// A property violation with the exact step where it failed and why.
#[derive(Clone, Debug)]
pub struct Violation {
    pub property: String,
    pub step: usize,
    pub detail: String,
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "property `{}` violated at step {}: {}", self.property, self.step, self.detail)
    }
}

/// A temporal property checked over a trace of `(state, snapshot)` pairs.
pub struct Property<S> {
    pub name: String,
    kind: PropertyKind<S>,
}

type CheckPred<S> = Box<dyn Fn(&S, &Snapshot) -> CheckResult>;
type BoolPred<S> = Box<dyn Fn(&S, &Snapshot) -> bool>;
type TransitionPred<S> = Box<dyn Fn(&Snapshot, &Step, &S, &Snapshot) -> CheckResult>;

enum PropertyKind<S> {
    /// `G φ`: must hold at every step (including step 0).
    Always(CheckPred<S>),
    /// `F φ`: must hold at least once during the trace.
    Eventually(BoolPred<S>),
    /// `G (trigger -> response)`: whenever `trigger` holds, `response` must hold immediately.
    AlwaysImplies {
        trigger: BoolPred<S>,
        response: CheckPred<S>,
    },
    /// `G (trigger -> F_{\le k} response)`: whenever `trigger` holds, `response` must become true
    /// within `within_steps` steps.
    AlwaysLeadsTo {
        trigger: BoolPred<S>,
        within_steps: usize,
        response: BoolPred<S>,
    },
    /// `G R(prev, step, curr)`: relational invariant across consecutive snapshots.
    AlwaysTransition(TransitionPred<S>),
}

impl<S> Property<S> {
    /// Safety invariant (`G φ`): must hold on every state and frame.
    pub fn always(
        name: impl Into<String>,
        pred: impl Fn(&S, &Snapshot) -> CheckResult + 'static,
    ) -> Self {
        Self { name: name.into(), kind: PropertyKind::Always(Box::new(pred)) }
    }

    /// Liveness property (`F φ`): must hold at least once before the trace finishes.
    pub fn eventually(
        name: impl Into<String>,
        pred: impl Fn(&S, &Snapshot) -> bool + 'static,
    ) -> Self {
        Self { name: name.into(), kind: PropertyKind::Eventually(Box::new(pred)) }
    }

    /// Conditional safety (`G (trigger -> response)`).
    pub fn always_implies(
        name: impl Into<String>,
        trigger: impl Fn(&S, &Snapshot) -> bool + 'static,
        response: impl Fn(&S, &Snapshot) -> CheckResult + 'static,
    ) -> Self {
        Self {
            name: name.into(),
            kind: PropertyKind::AlwaysImplies { trigger: Box::new(trigger), response: Box::new(response) },
        }
    }

    /// Bounded response (`G (trigger -> F_{\le within_steps} response)`).
    pub fn always_leads_to(
        name: impl Into<String>,
        trigger: impl Fn(&S, &Snapshot) -> bool + 'static,
        within_steps: usize,
        response: impl Fn(&S, &Snapshot) -> bool + 'static,
    ) -> Self {
        Self {
            name: name.into(),
            kind: PropertyKind::AlwaysLeadsTo {
                trigger: Box::new(trigger),
                within_steps,
                response: Box::new(response),
            },
        }
    }

    /// Transition invariant checking `(prev_snap, action, curr_state, curr_snap)` after each step.
    pub fn always_transition(
        name: impl Into<String>,
        pred: impl Fn(&Snapshot, &Step, &S, &Snapshot) -> CheckResult + 'static,
    ) -> Self {
        Self { name: name.into(), kind: PropertyKind::AlwaysTransition(Box::new(pred)) }
    }
}

/// Per-run evaluator tracking temporal obligations (`eventually`, `always_leads_to`) across steps.
pub(crate) struct Monitor<'a, S> {
    properties: &'a [Property<S>],
    eventually_satisfied: Vec<bool>,
    /// Active `(trigger_step, deadline_step)` obligations per property index.
    pending_leads_to: Vec<Vec<(usize, usize)>>,
}

impl<'a, S> Monitor<'a, S> {
    pub fn new(properties: &'a [Property<S>]) -> Self {
        let n = properties.len();
        Self {
            properties,
            eventually_satisfied: vec![false; n],
            pending_leads_to: vec![Vec::new(); n],
        }
    }

    pub fn observe(
        &mut self,
        prev: Option<(&Snapshot, &Step)>,
        state: &S,
        snap: &Snapshot,
    ) -> Option<Violation> {
        for (i, prop) in self.properties.iter().enumerate() {
            match &prop.kind {
                PropertyKind::Always(pred) => {
                    if let Err(detail) = pred(state, snap) {
                        return Some(Violation { property: prop.name.clone(), step: snap.step, detail });
                    }
                }
                PropertyKind::Eventually(pred) => {
                    if !self.eventually_satisfied[i] && pred(state, snap) {
                        self.eventually_satisfied[i] = true;
                    }
                }
                PropertyKind::AlwaysImplies { trigger, response } => {
                    if trigger(state, snap)
                        && let Err(detail) = response(state, snap)
                    {
                        return Some(Violation { property: prop.name.clone(), step: snap.step, detail });
                    }
                }
                PropertyKind::AlwaysLeadsTo { trigger, within_steps, response } => {
                    if trigger(state, snap) {
                        self.pending_leads_to[i].push((snap.step, snap.step + within_steps));
                    }
                    if response(state, snap) {
                        self.pending_leads_to[i].clear();
                    } else if let Some(&(triggered_at, deadline)) =
                        self.pending_leads_to[i].iter().find(|&&(_, dl)| snap.step >= dl)
                    {
                        return Some(Violation {
                            property: prop.name.clone(),
                            step: snap.step,
                            detail: format!(
                                "triggered at step {triggered_at} but response did not hold by step {deadline}"
                            ),
                        });
                    }
                }
                PropertyKind::AlwaysTransition(pred) => {
                    if let Some((prev_snap, step)) = prev
                        && let Err(detail) = pred(prev_snap, step, state, snap)
                    {
                        return Some(Violation { property: prop.name.clone(), step: snap.step, detail });
                    }
                }
            }
        }
        None
    }

    /// Final check at the end of a trace for unfulfilled liveness properties (`eventually` and
    /// open `always_leads_to` obligations).
    pub fn finish(&self, final_step: usize) -> Option<Violation> {
        for (i, prop) in self.properties.iter().enumerate() {
            match &prop.kind {
                PropertyKind::Eventually(_) if !self.eventually_satisfied[i] => {
                    return Some(Violation {
                        property: prop.name.clone(),
                        step: final_step,
                        detail: "liveness property never became true during the trace".into(),
                    });
                }
                PropertyKind::AlwaysLeadsTo { .. } => {
                    if let Some(&(triggered_at, _)) = self.pending_leads_to[i].first() {
                        return Some(Violation {
                            property: prop.name.clone(),
                            step: final_step,
                            detail: format!(
                                "triggered at step {triggered_at} and remained unsatisfied at end of trace"
                            ),
                        });
                    }
                }
                _ => {}
            }
        }
        None
    }
}
