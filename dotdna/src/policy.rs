//! Policy: static human-set rules (blueprint B4) + actor locks + cap inhibits.
//! Evaluation order is fixed and recorded (blueprint §5.2): actor lock → cap
//! inhibit → first matching rule → pass. A disabled matching rule yields
//! `PassArmed` — evaluated, inert — the original design's best idea, kept.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::dot::{Action, Control, Decision};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Rule {
    pub control: Control,
    /// Disabled = armed-but-inert.
    pub enabled: bool,
    pub actor: Option<String>,
    pub event: Option<String>,
    pub cap: Option<String>,
    pub cpu: Option<String>,
    /// Bit-toss probability in [0,1].
    #[serde(default)]
    pub p: f64,
    pub shunt_to: Option<String>,
    pub fake_result: Option<Value>,
}

impl Rule {
    pub fn new(control: Control) -> Self {
        Self {
            control,
            enabled: true,
            actor: None,
            event: None,
            cap: None,
            cpu: None,
            p: 0.5,
            shunt_to: None,
            fake_result: None,
        }
    }
    pub fn matches(&self, actor: &str, event: &str, cap: Option<&str>, cpu: Option<&str>) -> bool {
        self.actor.as_deref().is_none_or(|a| a == actor)
            && self.event.as_deref().is_none_or(|e| e == event)
            && self.cap.as_deref().is_none_or(|c| Some(c) == cap)
            && self.cpu.as_deref().is_none_or(|c| Some(c) == cpu)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Policy {
    pub rules: Vec<Rule>,
    pub locks: HashSet<String>,
    pub inhibits: HashSet<String>,
    pub generation: u64,
}

impl Policy {
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(clippy::too_many_arguments)] // decision builder: all stamped fields, one call site family
    fn decision(
        &self,
        action: Action,
        control: Control,
        allowed: bool,
        armed: bool,
        reason: &str,
        seq: u64,
        trace_id: &str,
        shunt_to: Option<String>,
        result: Option<Value>,
    ) -> Decision {
        Decision {
            action,
            control,
            allowed,
            armed,
            shunt_to,
            result,
            reason: reason.to_owned(),
            policy_generation: self.generation,
            seq,
            trace_id: trace_id.to_owned(),
        }
    }

    /// `toss_roll` is supplied by the fence (deterministic from the chain).
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate(
        &self,
        actor: &str,
        event: &str,
        cap: Option<&str>,
        cpu: Option<&str>,
        seq: u64,
        trace_id: &str,
        toss_roll: f64,
    ) -> Decision {
        if self.locks.contains(actor) {
            return self.decision(
                Action::Locked,
                Control::Lock,
                false,
                false,
                &format!("actor {actor} locked"),
                seq,
                trace_id,
                None,
                None,
            );
        }
        if let Some(cap) = cap
            && self.inhibits.contains(cap)
        {
            return self.decision(
                Action::Inhibit,
                Control::Inhibit,
                false,
                false,
                &format!("cap {cap} inhibited"),
                seq,
                trace_id,
                None,
                None,
            );
        }
        let Some(rule) = self
            .rules
            .iter()
            .find(|r| r.matches(actor, event, cap, cpu))
        else {
            return self.decision(
                Action::Pass,
                Control::Pass,
                true,
                false,
                "no rule",
                seq,
                trace_id,
                None,
                None,
            );
        };
        if !rule.enabled {
            return self.decision(
                Action::PassArmed,
                rule.control,
                true,
                true,
                &format!("{} armed", rule.control.as_str()),
                seq,
                trace_id,
                rule.shunt_to.clone(),
                None,
            );
        }
        match rule.control {
            Control::Pass => self.decision(
                Action::Pass,
                Control::Pass,
                true,
                false,
                "rule pass",
                seq,
                trace_id,
                None,
                None,
            ),
            Control::Skip => self.decision(
                Action::Skip,
                Control::Skip,
                false,
                false,
                "rule skip",
                seq,
                trace_id,
                None,
                None,
            ),
            Control::Lock => self.decision(
                Action::Locked,
                Control::Lock,
                false,
                false,
                "rule lock",
                seq,
                trace_id,
                None,
                None,
            ),
            Control::Inhibit => self.decision(
                Action::Inhibit,
                Control::Inhibit,
                false,
                false,
                "rule inhibit",
                seq,
                trace_id,
                None,
                None,
            ),
            Control::BitToss => {
                let dropped = toss_roll < rule.p.clamp(0.0, 1.0);
                self.decision(
                    if dropped {
                        Action::BitTossed
                    } else {
                        Action::Pass
                    },
                    Control::BitToss,
                    !dropped,
                    false,
                    &format!("p={:.2} roll={toss_roll:.3}", rule.p),
                    seq,
                    trace_id,
                    None,
                    None,
                )
            }
            Control::Shunt => self.decision(
                Action::Shunted,
                Control::Shunt,
                true,
                false,
                "rule shunt",
                seq,
                trace_id,
                rule.shunt_to.clone(),
                None,
            ),
            Control::Plausibility => self.decision(
                Action::Faked,
                Control::Plausibility,
                true,
                false,
                "rule plausibility",
                seq,
                trace_id,
                None,
                rule.fake_result.clone(),
            ),
            Control::TapDump => self.decision(
                Action::Tapped,
                Control::TapDump,
                true,
                false,
                "rule tap_dump",
                seq,
                trace_id,
                None,
                None,
            ),
        }
    }

    pub fn lock_actor(&mut self, actor: &str) {
        if self.locks.insert(actor.to_owned()) {
            self.generation = self.generation.wrapping_add(1);
        }
    }
    pub fn unlock_actor(&mut self, actor: &str) {
        if self.locks.remove(actor) {
            self.generation = self.generation.wrapping_add(1);
        }
    }
    pub fn inhibit_cap(&mut self, cap: &str) {
        if self.inhibits.insert(cap.to_owned()) {
            self.generation = self.generation.wrapping_add(1);
        }
    }
    pub fn uninhibit_cap(&mut self, cap: &str) {
        if self.inhibits.remove(cap) {
            self.generation = self.generation.wrapping_add(1);
        }
    }
    pub fn set_rule(&mut self, rule: Rule) {
        // Replace an identical-scope rule for the same control, else append.
        if let Some(slot) = self.rules.iter_mut().find(|r| {
            r.control == rule.control
                && r.actor == rule.actor
                && r.event == rule.event
                && r.cap == rule.cap
                && r.cpu == rule.cpu
        }) {
            *slot = rule;
        } else {
            self.rules.push(rule);
        }
        self.generation = self.generation.wrapping_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dot::Control;

    fn eval(policy: &Policy, actor: &str) -> Decision {
        policy.evaluate(actor, "agent.net", Some("network"), Some("p0"), 1, "t", 0.0)
    }

    #[test]
    fn disabled_rule_is_armed_not_gone() {
        let mut p = Policy::new();
        let mut r = Rule::new(Control::Skip);
        r.enabled = false;
        p.set_rule(r);
        let d = eval(&p, "a");
        assert!(d.allowed && d.armed && d.action == Action::PassArmed);
    }

    #[test]
    fn lock_and_inhibit_beat_rules() {
        let mut p = Policy::new();
        p.set_rule(Rule::new(Control::Pass));
        p.lock_actor("bad");
        assert!(!eval(&p, "bad").allowed);
        assert!(eval(&p, "good").allowed);
        let mut p2 = Policy::new();
        p2.inhibit_cap("network");
        assert!(!eval(&p2, "anyone").allowed);
    }

    #[test]
    fn bit_toss_bounds() {
        let mut p = Policy::new();
        let mut r = Rule::new(Control::BitToss);
        r.p = 0.0;
        p.set_rule(r.clone());
        assert!(eval(&p, "a").allowed);
        r.p = 1.0;
        p.set_rule(r);
        assert!(!eval(&p, "a").allowed);
    }

    #[test]
    fn generation_bumps_only_on_real_change() {
        let mut p = Policy::new();
        let g0 = p.generation;
        p.lock_actor("a");
        assert_eq!(p.generation, g0 + 1);
        p.lock_actor("a"); // already locked: no bump
        assert_eq!(p.generation, g0 + 1);
        p.unlock_actor("a");
        assert_eq!(p.generation, g0 + 2);
    }
}
