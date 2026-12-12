//! Core dot/decision types. See blueprint §3 (nine controls) and §5.1.

use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// The nine original controls. CPU/actor/cap scoping is a *dimension* of a
/// rule (`policy::Rule`), not a tenth control.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Control {
    Pass,
    Skip,
    Lock,
    Inhibit,
    BitToss,
    Shunt,
    Plausibility,
    TapDump,
}

impl Control {
    pub fn parse(name: &str) -> Result<Self, String> {
        Ok(match name {
            "pass" => Self::Pass,
            "skip" => Self::Skip,
            "lock" => Self::Lock,
            "inhibit" => Self::Inhibit,
            "bit_toss" | "bit-toss" | "bittoss" => Self::BitToss,
            "shunt" => Self::Shunt,
            "plausibility" => Self::Plausibility,
            "tap_dump" | "tap" | "tap-dump" | "secondary_tap" => Self::TapDump,
            other => return Err(format!("unknown control: {other}")),
        })
    }
    /// Python dashboard dialect name (tap / bittoss).
    pub fn python_name(self) -> &'static str {
        match self {
            Self::TapDump => "tap",
            Self::BitToss => "bittoss",
            other => other.as_str(),
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Skip => "skip",
            Self::Lock => "lock",
            Self::Inhibit => "inhibit",
            Self::BitToss => "bit_toss",
            Self::Shunt => "shunt",
            Self::Plausibility => "plausibility",
            Self::TapDump => "tap_dump",
        }
    }
}

/// What happened to this action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Pass,
    /// A matching rule exists but is disabled: evaluated, inert (`pass(armed)`).
    PassArmed,
    Skip,
    Locked,
    Inhibit,
    BitTossed,
    Shunted,
    Faked,
    Tapped,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::PassArmed => "pass(armed)",
            Self::Skip => "skip",
            Self::Locked => "locked",
            Self::Inhibit => "inhibit",
            Self::BitTossed => "bit_tossed",
            Self::Shunted => "shunted",
            Self::Faked => "faked",
            Self::Tapped => "tapped",
        }
    }
}

/// One constant ID riding every hop of a logical action/tree (blueprint A5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceContext {
    pub trace_id: String,
    pub span_id: String,
    pub parent_span: Option<String>,
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn random_hex(bytes: usize) -> String {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut seed = format!("{}:{}:{}:{}", std::process::id(), n, nanos, bytes);
    let mut out = String::new();
    while out.len() < bytes * 2 {
        let digest = Sha256::digest(seed.as_bytes());
        out.extend(digest.iter().map(|b| format!("{b:02x}")));
        seed = format!("{seed}:{nanos}:{n}");
    }
    out.truncate(bytes * 2);
    out
}

impl TraceContext {
    pub fn mint() -> Self {
        Self {
            trace_id: random_hex(16),
            span_id: random_hex(8),
            parent_span: None,
        }
    }
    pub fn child(&self) -> Self {
        Self {
            trace_id: self.trace_id.clone(),
            span_id: random_hex(8),
            parent_span: Some(self.span_id.clone()),
        }
    }
    /// Continue an existing trace (e.g. from `report_dot.py`'s caller).
    pub fn continuing(trace_id: &str) -> Self {
        Self {
            trace_id: trace_id.to_owned(),
            span_id: random_hex(8),
            parent_span: None,
        }
    }
}

/// The verdict for one dot. `blocked` is derived, never independently set, so
/// a decision cannot say "blocked but allowed" (blueprint B11: every field
/// that matters — seq, trace, generation — is stamped here).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Decision {
    pub action: Action,
    pub control: Control,
    pub allowed: bool,
    pub armed: bool,
    pub shunt_to: Option<String>,
    pub result: Option<Value>,
    pub reason: String,
    pub policy_generation: u64,
    pub seq: u64,
    pub trace_id: String,
}

impl Decision {
    pub fn blocked(&self) -> bool {
        !self.allowed
    }
    pub fn label(&self) -> String {
        format!("{}({})", self.action.as_str(), self.reason)
    }
    /// Action string in the original Python dashboard/API dialect:
    /// blocked covers skip/lock/inhibit/bit-toss drops.
    pub fn python_action(&self) -> &'static str {
        match self.action {
            Action::Pass => "pass",
            Action::PassArmed => "pass(armed)",
            Action::Skip | Action::Locked | Action::Inhibit | Action::BitTossed => "blocked",
            Action::Shunted => "shunted",
            Action::Faked => "faked",
            Action::Tapped => "tapped",
        }
    }
}

impl Default for Decision {
    fn default() -> Self {
        Self {
            action: Action::Pass,
            control: Control::Pass,
            allowed: true,
            armed: false,
            shunt_to: None,
            result: None,
            reason: "default".into(),
            policy_generation: 0,
            seq: 0,
            trace_id: String::new(),
        }
    }
}

/// One recorded action. `hash` chains to `prev_hash` (store.rs); the decision
/// fields are copied into `fields` at emit time so the chain covers them.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Dot {
    pub seq: u64,
    pub trace_id: String,
    pub span_id: String,
    pub parent_span: Option<String>,
    pub ts_ms: u64,
    pub event: String,
    pub actor: String,
    pub cap: Option<String>,
    pub cpu: Option<String>,
    pub fields: Map<String, Value>,
    pub prev_hash: String,
    pub hash: String,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// SHA-256 over the canonical JSON of the dot with `hash` blanked.
pub fn hash_dot(dot: &Dot) -> String {
    let mut canon = dot.clone();
    canon.hash = String::new();
    let bytes = serde_json::to_vec(&canon).expect("dot serialization cannot fail");
    Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Deterministic bit-toss roll in [0,1) from (seed, seq, prev_hash): the
/// decision is replayable from the chain, so it cannot be chosen after the fact.
pub fn toss_roll(seed: u64, seq: u64, prev_hash: &str) -> f64 {
    let digest = Sha256::digest(format!("{seed}:{seq}:{prev_hash}").as_bytes());
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(buf) as f64 / u64::MAX as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_child_keeps_trace_and_links_parent() {
        let root = TraceContext::mint();
        let kid = root.child();
        assert_eq!(kid.trace_id, root.trace_id);
        assert_eq!(kid.parent_span.as_deref(), Some(root.span_id.as_str()));
        assert_ne!(kid.span_id, root.span_id);
        assert_eq!(root.trace_id.len(), 32);
    }

    #[test]
    fn toss_roll_is_deterministic_and_bounded() {
        for seq in 0..200 {
            let r = toss_roll(7, seq, "abc");
            assert!((0.0..=1.0).contains(&r));
            assert_eq!(r, toss_roll(7, seq, "abc"));
            assert_ne!(r, toss_roll(8, seq, "abc"));
        }
    }

    #[test]
    fn control_parse_round_trips() {
        for c in [
            Control::Pass,
            Control::Skip,
            Control::Lock,
            Control::Inhibit,
            Control::BitToss,
            Control::Shunt,
            Control::Plausibility,
            Control::TapDump,
        ] {
            assert_eq!(Control::parse(c.as_str()).unwrap(), c);
        }
        assert!(Control::parse("nonsense").is_err());
    }
}
