//! **rune-bombadil**: Bombadil-inspired autonomous property-based UI explorer and LTL invariant
//! checker for native [Rune](https://github.com/anomalyco/rune) applications.
//!
//! Instead of only testing hand-written happy paths, `Bombadil` autonomously explores sequences of
//! clicks, right-clicks, popup menu selections, multi-frame drags, text entry, scrolling, theme
//! flips, viewport resizes, and app-specific actions while checking temporal and geometric
//! invariants on every single step and frame. When a property breaks, it automatically shrinks the
//! failing sequence to a minimal reproducible counterexample.

pub mod action;
pub mod explorer;
pub mod invariants;
pub mod ltl;
pub mod rng;
pub mod snapshot;

pub use action::{AutoConfig, SpecialKey, Step};
pub use explorer::{Bombadil, FailureReport, JitterWatch, RunReport};
pub use ltl::{CheckResult, Property, Violation};
pub use snapshot::Snapshot;
