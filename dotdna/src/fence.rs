//! The fence: `dot()` + `guard()` — the corrected `dot_auto.py` port.
//! See blueprint §5.2–5.3. Policy changes are dotted system events (A3/B4);
//! locks and spend replay from the chain on startup (A4).

use std::fmt;
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};

use crate::{
    alerts::{Alert, AlertSink, NoopSink},
    dot::{Action, Control, Decision, Dot, TraceContext, hash_dot, now_ms, toss_roll},
    meters::Meters,
    policy::{Policy, Rule},
    store::Store,
};

#[derive(Clone, Debug)]
pub struct DotBlocked {
    pub decision: Decision,
}

impl fmt::Display for DotBlocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "dotdna blocked: {}", self.decision.label())
    }
}
impl std::error::Error for DotBlocked {}

#[derive(Debug)]
pub enum GuardOutcome<T> {
    Ran(T),
    /// Plausibility control returned a canned result; the closure never ran.
    Faked(Value),
}

#[derive(Debug)]
pub enum GuardError<E> {
    Blocked(Box<DotBlocked>),
    Failed(E),
}

impl<E> fmt::Display for GuardError<E>
where
    E: fmt::Display,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Blocked(b) => write!(f, "{b}"),
            Self::Failed(e) => write!(f, "{e}"),
        }
    }
}
impl<E: fmt::Debug + fmt::Display> std::error::Error for GuardError<E> {}

pub struct Fence {
    policy: Arc<Mutex<Policy>>,
    meters: Arc<Mutex<Meters>>,
    store: Arc<Mutex<Box<dyn Store>>>,
    alerts: Arc<dyn AlertSink>,
    seed: u64,
    next_seq: Arc<Mutex<u64>>,
}

impl Fence {
    pub fn new(store: Box<dyn Store>) -> Self {
        Self::with_policy(store, Policy::new())
    }

    /// Seeded policy (Python starter rules, all globals armed-off).
    pub fn seeded(store: Box<dyn Store>) -> Self {
        Self::with_policy(store, Policy::seeded())
    }

    fn with_policy(store: Box<dyn Store>, policy: Policy) -> Self {
        let len = store.len() as u64;
        Self {
            policy: Arc::new(Mutex::new(policy)),
            meters: Arc::new(Mutex::new(Meters::new())),
            store: Arc::new(Mutex::new(store)),
            alerts: Arc::new(NoopSink),
            seed: 0xD07D_A11CE,
            next_seq: Arc::new(Mutex::new(len + 1)),
        }
    }

    pub fn with_alerts(mut self, alerts: Arc<dyn AlertSink>) -> Self {
        self.alerts = alerts;
        self
    }

    pub fn spend_snapshot(&self) -> Vec<(String, f64)> {
        self.meters.lock().unwrap().spend_snapshot()
    }
    pub fn tap_len(&self) -> usize {
        self.store.lock().unwrap().tap_len()
    }

    pub fn with_seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }

    pub fn policy(&self) -> Arc<Mutex<Policy>> {
        self.policy.clone()
    }
    pub fn meters(&self) -> Arc<Mutex<Meters>> {
        self.meters.clone()
    }
    pub fn store_len(&self) -> usize {
        self.store.lock().unwrap().len()
    }
    pub fn verify(&self) -> Result<usize, String> {
        self.store.lock().unwrap().verify()
    }
    pub fn head(&self) -> String {
        self.store.lock().unwrap().chain_head()
    }
    pub fn recent(&self, n: usize) -> Vec<Dot> {
        self.store.lock().unwrap().recent(n)
    }

    /// Emit one dot and return its decision. The decision is stamped into the
    /// dot's fields before chaining, so the log covers verdicts (B11).
    #[allow(clippy::too_many_arguments)]
    pub fn dot_ctx(
        &self,
        ctx: &TraceContext,
        event: &str,
        actor: &str,
        cap: Option<&str>,
        cpu: Option<&str>,
        fields: Map<String, Value>,
    ) -> Decision {
        let seq = {
            let mut g = self.next_seq.lock().unwrap();
            let s = *g;
            *g += 1;
            s
        };
        let prev_hash = self.store.lock().unwrap().chain_head();
        let roll = toss_roll(self.seed, seq, &prev_hash);
        let decision = self.policy.lock().unwrap().evaluate(
            actor,
            event,
            cap,
            cpu,
            Some(&fields),
            seq,
            &ctx.trace_id,
            roll,
        );
        let mut stamped = fields;
        stamped.insert("decision_action".into(), json!(decision.action.as_str()));
        stamped.insert("decision_control".into(), json!(decision.control.as_str()));
        stamped.insert(
            "policy_generation".into(),
            json!(decision.policy_generation),
        );
        stamped.insert("armed".into(), json!(decision.armed));
        let mut dot = Dot {
            seq,
            trace_id: ctx.trace_id.clone(),
            span_id: ctx.span_id.clone(),
            parent_span: ctx.parent_span.clone(),
            ts_ms: now_ms(),
            event: event.to_owned(),
            actor: actor.to_owned(),
            cap: cap.map(str::to_owned),
            cpu: cpu.map(str::to_owned),
            fields: stamped,
            prev_hash: prev_hash.clone(),
            hash: String::new(),
        };
        dot.hash = hash_dot(&dot);
        {
            let mut store = self.store.lock().unwrap();
            // Deny decisions must not wait on storage errors to be *reported* to
            // the caller in-process; persistence failure is surfaced via verify
            // and the demo/server logs. (Blueprint §5.5: never block on disk.)
            let _ = store.append(&dot);
            if decision.action == Action::Tapped {
                let _ = store.append_tap(&dot);
            }
        }
        // Python `_apply(lock)` side-effect, done outside evaluate (&self):
        // a LOCK-rule hit freezes the actor for *later* dots (this dot is
        // already blocked and sealed). No-op if already locked.
        if decision.control == Control::Lock && decision.action == Action::Locked && !decision.armed
        {
            self.policy.lock().unwrap().lock_actor(actor);
        }
        // Out-of-band alert on every blocked dot (M3/B3). System dots are
        // never blocked by construction, so no alert loop is possible.
        if decision.blocked() {
            self.alerts
                .alert(&Alert::from_decision(event, actor, &decision));
        }
        decision
    }

    pub fn dot(&self, event: &str, actor: &str, cap: Option<&str>, cpu: Option<&str>) -> Decision {
        self.dot_ctx(&TraceContext::mint(), event, actor, cap, cpu, Map::new())
    }

    fn system_dot(&self, event: &str, mut fields: Map<String, Value>) -> Decision {
        fields.insert("system".into(), json!(true));
        self.dot_ctx(&TraceContext::mint(), event, "dotdna", None, None, fields)
    }

    /// Lock an actor. The lock itself is a dotted system event (A3).
    pub fn lock_actor(&self, actor: &str) {
        let mut f = Map::new();
        f.insert("target_actor".into(), json!(actor));
        f.insert("target_event".into(), json!("policy.lock"));
        self.system_dot("policy.lock", f);
        self.policy.lock().unwrap().lock_actor(actor);
        // Re-emit generation-visible marker dot is unnecessary: mutations
        // bump generation inside Policy; the lock dot above precedes it by
        // one step (documented ordering, blueprint §5.2).
    }

    pub fn unlock_actor(&self, actor: &str) {
        let mut f = Map::new();
        f.insert("target_actor".into(), json!(actor));
        self.system_dot("policy.unlock", f);
        self.policy.lock().unwrap().unlock_actor(actor);
    }

    pub fn inhibit_cap(&self, cap: &str) {
        let mut f = Map::new();
        f.insert("target_cap".into(), json!(cap));
        self.system_dot("policy.inhibit", f);
        self.policy.lock().unwrap().inhibit_cap(cap);
    }

    pub fn uninhibit_cap(&self, cap: &str) {
        let mut f = Map::new();
        f.insert("target_cap".into(), json!(cap));
        self.system_dot("policy.uninhibit", f);
        self.policy.lock().unwrap().uninhibit_cap(cap);
    }

    pub fn set_rule(&self, rule: Rule) {
        let mut f = Map::new();
        f.insert("control".into(), json!(rule.control.as_str()));
        f.insert("enabled".into(), json!(rule.enabled));
        if let Ok(v) = serde_json::to_value(&rule) {
            f.insert("rule".into(), v);
        }
        self.system_dot("policy.rule", f);
        self.policy.lock().unwrap().set_rule(rule);
    }

    /// Toggle a control globally (Python dashboard switch). Dotted.
    pub fn set_global(&self, control: Control, on: bool) {
        let mut f = Map::new();
        f.insert("control".into(), json!(control.as_str()));
        f.insert("on".into(), json!(on));
        self.system_dot("policy.control", f);
        self.policy.lock().unwrap().set_global(control, on);
    }

    /// Update bittoss/shunt params (Python dashboard params). Dotted.
    pub fn set_params(&self, bittoss_p: Option<f64>, shunt_to: Option<&str>) {
        let mut f = Map::new();
        if let Some(p) = bittoss_p {
            f.insert("bittoss_p".into(), json!(p));
        }
        if let Some(to) = shunt_to {
            f.insert("shunt_to".into(), json!(to));
        }
        self.system_dot("policy.params", f);
        self.policy.lock().unwrap().set_params(bittoss_p, shunt_to);
    }

    /// Replay locks/inhibits/spend from the chain (A4: restart ≠ amnesty).
    pub fn replay(&self) {
        let dots = self.store.lock().unwrap().all();
        let mut policy = self.policy.lock().unwrap();
        let mut meters = self.meters.lock().unwrap();
        for d in &dots {
            match d.event.as_str() {
                "policy.lock" => {
                    if let Some(a) = d.fields.get("target_actor").and_then(Value::as_str) {
                        policy.locks.insert(a.to_owned());
                    }
                }
                "policy.unlock" => {
                    if let Some(a) = d.fields.get("target_actor").and_then(Value::as_str) {
                        policy.locks.remove(a);
                    }
                }
                "policy.inhibit" => {
                    if let Some(c) = d.fields.get("target_cap").and_then(Value::as_str) {
                        policy.inhibits.insert(c.to_owned());
                    }
                }
                "policy.uninhibit" => {
                    if let Some(c) = d.fields.get("target_cap").and_then(Value::as_str) {
                        policy.inhibits.remove(c);
                    }
                }
                "policy.control" => {
                    let c = d
                        .fields
                        .get("control")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let on = d.fields.get("on").and_then(Value::as_bool).unwrap_or(false);
                    if let Ok(control) = crate::dot::Control::parse(c) {
                        policy.global_enabled.insert(control, on);
                    }
                }
                "policy.params" => {
                    if let Some(p) = d.fields.get("bittoss_p").and_then(Value::as_f64) {
                        policy.bittoss_p = p.clamp(0.0, 1.0);
                    }
                    if let Some(to) = d.fields.get("shunt_to").and_then(Value::as_str) {
                        policy.shunt_to = to.to_owned();
                    }
                }
                _ => {}
            }
            if let Some(cost) = d.fields.get("cost_usd").and_then(Value::as_f64)
                && d.fields.get("decision_action").and_then(Value::as_str) == Some("pass")
            {
                meters.restore_spent(&d.actor, cost);
            }
        }
        policy.generation = policy.generation.max(dots.len() as u64);
    }

    /// Run `f` through the fence (blueprint §5.3):
    /// attempt-counted → budget-reserved → pre-dotted → blocked/faked short-circuit
    /// → run → settled (errors settle with the estimate and count as attempts).
    #[allow(clippy::too_many_arguments)]
    pub fn guard<T, E>(
        &self,
        ctx: &TraceContext,
        event: &str,
        actor: &str,
        cap: Option<&str>,
        cpu: Option<&str>,
        est_cost: f64,
        cost_from: impl Fn(&T) -> f64,
        f: impl FnOnce() -> Result<T, E>,
    ) -> Result<GuardOutcome<T>, GuardError<E>> {
        // 1) Loop guard on the attempt itself (A1).
        let trip = {
            let mut m = self.meters.lock().unwrap();
            m.record_attempt(actor, event, now_ms())
        };
        if let Some(trip) = trip {
            self.lock_actor(actor);
            let d = self.dot_ctx(ctx, event, actor, cap, cpu, {
                let mut m2 = Map::new();
                m2.insert("trip_kind".into(), json!(trip.kind));
                m2.insert("trip_detail".into(), json!(trip.detail));
                m2
            });
            return Err(GuardError::Blocked(Box::new(DotBlocked { decision: d })));
        }
        // 2) Budget reserve before spend (A2/B5).
        {
            let mut m = self.meters.lock().unwrap();
            if let Err(detail) = m.reserve(actor, est_cost) {
                drop(m);
                self.lock_actor(actor);
                let d = self.dot_ctx(ctx, event, actor, cap, cpu, {
                    let mut m2 = Map::new();
                    m2.insert("trip_kind".into(), json!("budget"));
                    m2.insert("trip_detail".into(), json!(detail));
                    m2
                });
                return Err(GuardError::Blocked(Box::new(DotBlocked { decision: d })));
            }
        }
        // 3) Pre-dot evaluation.
        let decision = self.dot_ctx(ctx, event, actor, cap, cpu, Map::new());
        if decision.blocked() {
            let _ = self.meters.lock().unwrap().settle(actor, est_cost, 0.0);
            return Err(GuardError::Blocked(Box::new(DotBlocked { decision })));
        }
        if decision.action == Action::Faked {
            let _ = self.meters.lock().unwrap().settle(actor, est_cost, 0.0);
            return Ok(GuardOutcome::Faked(decision.result.unwrap_or(Value::Null)));
        }
        // 4) Run, then settle in all paths (A1/A6).
        match f() {
            Ok(value) => {
                let actual = cost_from(&value);
                let trip = self.meters.lock().unwrap().settle(actor, est_cost, actual);
                if let Some(trip) = trip {
                    self.lock_actor(actor);
                    let _ = trip; // freeze dotted above; next call is blocked
                }
                let _ = Control::Pass; // (control naming anchor for readers)
                Ok(GuardOutcome::Ran(value))
            }
            Err(e) => {
                // Failed calls still spent the reservation estimate and have
                // already been attempt-counted — a retry storm cannot hide.
                let _ = self
                    .meters
                    .lock()
                    .unwrap()
                    .settle(actor, est_cost, est_cost);
                Err(GuardError::Failed(e))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{policy::Rule, store::MemStore};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn fence() -> Fence {
        Fence::new(Box::new(MemStore::new())).with_seed(42)
    }

    #[test]
    fn blocked_call_never_runs() {
        let f = fence();
        let mut r = Rule::new(Control::Skip);
        r.event = Some("agent.infer".into());
        f.set_rule(r);
        let ran = AtomicBool::new(false);
        let out: Result<GuardOutcome<i32>, GuardError<String>> = f.guard(
            &TraceContext::mint(),
            "agent.infer",
            "c0fi",
            Some("model"),
            None,
            0.0,
            |_| 0.0,
            || {
                ran.store(true, Ordering::SeqCst);
                Ok(1)
            },
        );
        assert!(!ran.load(Ordering::SeqCst));
        assert!(matches!(out, Err(GuardError::Blocked(_))));
    }

    #[test]
    fn plausibility_fakes_without_running() {
        let f = fence();
        let mut r = Rule::new(Control::Plausibility);
        r.event = Some("agent.infer".into());
        r.fake_result = Some(json!({"usd": 0.0, "text": "canned"}));
        f.set_rule(r);
        let ran = AtomicBool::new(false);
        let out: GuardOutcome<Value> = f
            .guard(
                &TraceContext::mint(),
                "agent.infer",
                "c0fi",
                Some("model"),
                None,
                0.0,
                |_| 0.0,
                || {
                    ran.store(true, Ordering::SeqCst);
                    Ok::<Value, String>(json!("real"))
                },
            )
            .unwrap();
        assert!(!ran.load(Ordering::SeqCst));
        match out {
            GuardOutcome::Faked(v) => assert_eq!(v["text"], "canned"),
            _ => panic!("expected Faked"),
        }
    }

    #[test]
    fn lock_freezes_actor_until_unlock_and_is_dotted() {
        let f = fence();
        f.lock_actor("z3");
        assert!(!f.dot("agent.net", "z3", Some("network"), None).allowed);
        f.unlock_actor("z3");
        assert!(f.dot("agent.net", "z3", Some("network"), None).allowed);
        let events: Vec<String> = f.recent(20).iter().map(|d| d.event.clone()).collect();
        assert!(events.iter().any(|e| e == "policy.lock"));
        assert!(events.iter().any(|e| e == "policy.unlock"));
    }

    #[test]
    fn budget_reserve_blocks_before_overspend_and_locks() {
        let f = fence();
        f.meters().lock().unwrap().set_budget("c0fi", 5.0);
        let ctx = TraceContext::mint();
        for _ in 0..2 {
            let out: Result<GuardOutcome<i32>, GuardError<String>> = f.guard(
                &ctx.child(),
                "agent.infer",
                "c0fi",
                Some("model"),
                None,
                2.0,
                |_| 2.0,
                || Ok(1),
            );
            assert!(matches!(out.unwrap(), GuardOutcome::Ran(1)));
        }
        // spent=4, next reserve 2 → 6 > 5: refused pre-call, actor locked.
        let out: Result<GuardOutcome<i32>, GuardError<String>> = f.guard(
            &ctx.child(),
            "agent.infer",
            "c0fi",
            Some("model"),
            None,
            2.0,
            |_| 2.0,
            || Ok(1),
        );
        assert!(matches!(out, Err(GuardError::Blocked(_))));
        assert!(!f.policy().lock().unwrap().locks.is_empty());
    }

    #[test]
    fn loop_guard_trips_on_failing_attempts() {
        let f = fence();
        f.meters().lock().unwrap().set_loop_guard(3, 60.0);
        let ctx = TraceContext::mint();
        for _ in 0..2 {
            let out: Result<GuardOutcome<i32>, GuardError<String>> = f.guard(
                &ctx.child(),
                "agent.retry",
                "r1",
                None,
                None,
                0.0,
                |_| 0.0,
                || Err::<i32, String>("boom".into()),
            );
            assert!(matches!(out, Err(GuardError::Failed(_))));
        }
        let third: Result<GuardOutcome<i32>, GuardError<String>> = f.guard(
            &ctx.child(),
            "agent.retry",
            "r1",
            None,
            None,
            0.0,
            |_| 0.0,
            || Err::<i32, String>("boom".into()),
        );
        assert!(
            matches!(third, Err(GuardError::Blocked(_))),
            "3rd failing attempt must trip loop guard"
        );
    }

    #[test]
    fn shunted_and_tapped_decisions() {
        let f = fence();
        let mut shunt = Rule::new(Control::Shunt);
        shunt.event = Some("agent.net".into());
        shunt.shunt_to = Some("http://127.0.0.1:9999/".into());
        f.set_rule(shunt);
        let d = f.dot("agent.net", "a", Some("network"), None);
        assert_eq!(d.shunt_to.as_deref(), Some("http://127.0.0.1:9999/"));

        let f2 = fence();
        let mut tap = Rule::new(Control::TapDump);
        tap.event = Some("agent.read".into());
        f2.set_rule(tap);
        let d2 = f2.dot("agent.read", "a", None, None);
        assert!(d2.allowed && d2.action == Action::Tapped);
        assert_eq!(f2.verify().unwrap(), 2); // rule dot + tap dot in main chain
    }

    #[test]
    fn chain_verifies_after_mixed_traffic() {
        let f = fence();
        let ctx = TraceContext::mint();
        f.dot_ctx(&ctx, "agent.net", "a", Some("network"), None, Map::new());
        f.dot_ctx(&ctx.child(), "agent.file", "a", None, None, Map::new());
        f.lock_actor("a");
        assert_eq!(f.verify().unwrap(), f.store_len());
    }
}
