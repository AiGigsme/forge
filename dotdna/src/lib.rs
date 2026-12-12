//! DotDNA core library (v0.1 scaffold — see `docs/DOTDNA_BLUEPRINT.md` in the
//! Forge workspace for the full review, bypass taxonomy B1–B11, and plan).
//!
//! A *dot* is one span: an action by an actor, carrying one constant trace ID.
//! `Fence::dot` evaluates policy and hash-chains the result; `Fence::guard`
//! makes enforcement physical (a blocked call never runs its closure).
//! Meters add per-actor budgets (reserve-then-settle) and an attempt-based
//! loop guard, correcting the Python `dot_auto.py` gaps A1–A8.

pub mod alerts;
pub mod dot;
pub mod fence;
pub mod meters;
pub mod policy;
pub mod server;
pub mod store;

pub use alerts::{Alert, AlertSink};
pub use dot::{Action, Control, Decision, Dot, TraceContext};
pub use fence::{DotBlocked, Fence, GuardError, GuardOutcome};
pub use meters::{Meters, Trip};
pub use policy::{Policy, Rule};
pub use store::{JsonlStore, MemStore, Store};
