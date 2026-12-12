//! Policy: static human-set rules (blueprint B4) + actor locks + cap inhibits.
//! Two-tier, reconciled with the real Python `dotdna.py` (2026-12-12 probe):
//! a rule must be enabled *and* its control globally enabled to bite; a
//! globally-off control yields `PassArmed` (evaluated, inert, stops at the
//! first enabled matching rule). Disabled rules are skipped (fallback rules
//! behind them still evaluate). Programmatic `set_rule` also enables the
//! control globally — intent of the caller — while `Policy::seeded` keeps
//! every global off, mirroring the Python dashboard defaults.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::dot::{Action, Control, Decision};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Rule {
    /// Python-compatible rule name (seeded rules carry theirs).
    #[serde(default)]
    pub name: String,
    pub control: Control,
    /// Disabled rules are skipped entirely (Python semantics).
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
    /// Extra exact matches against dot fields (Python `match` dict could
    /// match `fields` too, e.g. dest=1.1.1.1).
    #[serde(default)]
    pub match_fields: Vec<(String, String)>,
}

impl Rule {
    pub fn new(control: Control) -> Self {
        Self {
            name: String::new(),
            control,
            enabled: true,
            actor: None,
            event: None,
            cap: None,
            cpu: None,
            p: 0.5,
            shunt_to: None,
            fake_result: None,
            match_fields: Vec::new(),
        }
    }
    pub fn named(name: &str, control: Control) -> Self {
        let mut r = Self::new(control);
        r.name = name.to_owned();
        r
    }
    pub fn matches(
        &self,
        actor: &str,
        event: &str,
        cap: Option<&str>,
        cpu: Option<&str>,
        fields: Option<&Map<String, Value>>,
    ) -> bool {
        self.actor.as_deref().is_none_or(|a| a == actor)
            && self.event.as_deref().is_none_or(|e| e == event)
            && self.cap.as_deref().is_none_or(|c| Some(c) == cap)
            && self.cpu.as_deref().is_none_or(|c| Some(c) == cpu)
            && self.match_fields.iter().all(|(k, v)| {
                fields
                    .and_then(|f| f.get(k))
                    .and_then(Value::as_str)
                    .is_some_and(|fv| fv == v)
            })
    }
    /// Python `match` dict rendering for /api/state compatibility.
    pub fn match_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        if let Some(v) = &self.actor {
            m.insert("actor".into(), Value::String(v.clone()));
        }
        if let Some(v) = &self.event {
            m.insert("event".into(), Value::String(v.clone()));
        }
        if let Some(v) = &self.cap {
            m.insert("cap".into(), Value::String(v.clone()));
        }
        if let Some(v) = &self.cpu {
            m.insert("cpu".into(), Value::String(v.clone()));
        }
        for (k, v) in &self.match_fields {
            m.insert(k.clone(), Value::String(v.clone()));
        }
        m
    }
}

#[derive(Clone, Debug)]
pub struct Policy {
    pub rules: Vec<Rule>,
    pub locks: HashSet<String>,
    pub inhibits: HashSet<String>,
    /// Global control gates (Python `enabled` dict). Pass is always on.
    pub global_enabled: HashMap<Control, bool>,
    /// Python params: bittoss probability / shunt target for rules that
    /// were seeded from them (params updates rewrite matching rules).
    pub bittoss_p: f64,
    pub shunt_to: String,
    pub generation: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            rules: Vec::new(),
            locks: HashSet::new(),
            inhibits: HashSet::new(),
            global_enabled: HashMap::new(),
            bittoss_p: 0.25,
            shunt_to: "sandbox://null".to_owned(),
            generation: 0,
        }
    }
}

impl Policy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn global_on(&self, control: Control) -> bool {
        control == Control::Pass || self.global_enabled.get(&control).copied().unwrap_or(false)
    }

    pub fn set_global(&mut self, control: Control, on: bool) {
        let was = self.global_on(control);
        self.global_enabled.insert(control, on);
        if was != on {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    pub fn set_params(&mut self, bittoss_p: Option<f64>, shunt_to: Option<&str>) {
        let mut changed = false;
        if let Some(p) = bittoss_p {
            self.bittoss_p = p.clamp(0.0, 1.0);
            for r in self
                .rules
                .iter_mut()
                .filter(|r| r.control == Control::BitToss)
            {
                r.p = self.bittoss_p;
            }
            changed = true;
        }
        if let Some(to) = shunt_to {
            self.shunt_to = to.to_owned();
            for r in self
                .rules
                .iter_mut()
                .filter(|r| r.control == Control::Shunt)
            {
                r.shunt_to = Some(self.shunt_to.clone());
            }
            changed = true;
        }
        if changed {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    /// Python-seeded starter rules, extended so every dashboard toggle has a
    /// reachable rule (in the Python original, inhibit/bittoss/shunt/
    /// plausibility had no seeded rule and their toggles were inert).
    /// Scopes are disjoint by event so first-match never shadows another.
    /// All globals stay OFF: seeded = armed, exactly like Python.
    pub fn seeded() -> Self {
        let mut p = Self::new();
        let mut net = Rule::named("net-not-allowlisted", Control::Skip);
        net.event = Some("agent.net".into());
        net.cap = Some("network".into());
        let mut shell = Rule::named("shell-spawn", Control::Lock);
        shell.cap = Some("shell".into());
        let mut fs = Rule::named("fs-escape", Control::TapDump);
        fs.cap = Some("fs".into());
        let mut fetch = Rule::named("fetch-shunt", Control::Shunt);
        fetch.event = Some("agent.fetch".into());
        fetch.shunt_to = Some(p.shunt_to.clone());
        let mut infer = Rule::named("infer-plausibility", Control::Plausibility);
        infer.event = Some("agent.infer".into());
        infer.fake_result = Some(serde_json::json!({"faked": true, "event": "agent.infer"}));
        let mut train = Rule::named("train-bittoss", Control::BitToss);
        train.event = Some("agent.train".into());
        train.p = p.bittoss_p;
        let mut spawn = Rule::named("spawn-inhibit", Control::Inhibit);
        spawn.event = Some("agent.spawn".into());
        p.rules = vec![net, shell, fs, fetch, infer, train, spawn];
        p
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
        fields: Option<&Map<String, Value>>,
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
        // Python semantics: disabled rules are invisible; the first enabled
        // matching rule decides — armed-stop if its control is globally off.
        let Some(rule) = self
            .rules
            .iter()
            .find(|r| r.enabled && r.matches(actor, event, cap, cpu, fields))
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
        if !self.global_on(rule.control) {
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
        // Replace by name when named, else identical scope+control; else append.
        // Setting a rule programmatically also enables its control globally
        // (the caller's intent), unlike seeded rules which stay armed.
        let control = rule.control;
        let slot = self.rules.iter_mut().find(|r| {
            (!rule.name.is_empty() && r.name == rule.name)
                || (r.control == rule.control
                    && r.actor == rule.actor
                    && r.event == rule.event
                    && r.cap == rule.cap
                    && r.cpu == rule.cpu
                    && r.match_fields == rule.match_fields)
        });
        if let Some(slot) = slot {
            *slot = rule;
        } else {
            self.rules.push(rule);
        }
        self.global_enabled.insert(control, true);
        self.generation = self.generation.wrapping_add(1);
    }

    /// Python-compatible state for /api/state and the dashboard.
    pub fn python_state(&self) -> Value {
        let enabled: Map<String, Value> = [
            Control::Skip,
            Control::Lock,
            Control::Inhibit,
            Control::BitToss,
            Control::Shunt,
            Control::Plausibility,
            Control::TapDump,
        ]
        .iter()
        .map(|c| (c.python_name().to_owned(), Value::Bool(self.global_on(*c))))
        .collect();
        let rules: Vec<Value> = self
            .rules
            .iter()
            .map(|r| {
                serde_json::json!({
                    "name": r.name,
                    "match": r.match_map(),
                    "control": r.control.python_name(),
                    "enabled": r.enabled,
                })
            })
            .collect();
        serde_json::json!({
            "enabled": enabled,
            "params": {
                "bittoss": {"p": self.bittoss_p},
                "shunt": {"to": self.shunt_to},
            },
            "rules": rules,
            "locks": self.locks.iter().cloned().collect::<Vec<_>>(),
            "inhibits": self.inhibits.iter().cloned().collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dot::Control;

    fn eval(policy: &Policy, actor: &str) -> Decision {
        policy.evaluate(
            actor,
            "agent.net",
            Some("network"),
            Some("p0"),
            None,
            1,
            "t",
            0.0,
        )
    }

    #[test]
    fn global_off_is_armed_disabled_rule_is_skipped() {
        // Python semantics: rule enabled + control globally off = pass(armed).
        let mut p = Policy::new();
        p.rules.push(Rule::new(Control::Skip));
        let d = eval(&p, "a");
        assert!(d.allowed && d.armed && d.action == Action::PassArmed);
        // Disabled rule is invisible: falls through to a later matching rule.
        let mut p2 = Policy::new();
        let mut off = Rule::new(Control::Skip);
        off.enabled = false;
        p2.rules.push(off);
        p2.set_global(Control::TapDump, true);
        p2.rules.push(Rule::new(Control::TapDump));
        let d2 = eval(&p2, "a");
        assert_eq!(d2.action, Action::Tapped);
    }

    #[test]
    fn seeded_rules_are_armed_and_every_toggle_reachable() {
        let p = Policy::seeded();
        assert_eq!(p.rules.len(), 7);
        // All globals off in seeded mode (Python dashboard default).
        for c in [
            Control::Skip,
            Control::Lock,
            Control::TapDump,
            Control::Shunt,
            Control::Plausibility,
            Control::BitToss,
            Control::Inhibit,
        ] {
            assert!(!p.global_on(c), "{c:?} must start armed-off");
        }
        // Disjoint scopes: each seeded rule is the first match for its event.
        for (ev, cap, ctrl) in [
            ("agent.net", Some("network"), Control::Skip),
            ("agent.shell", Some("shell"), Control::Lock),
            ("agent.file_write", Some("fs"), Control::TapDump),
            ("agent.fetch", Some("network"), Control::Shunt),
            ("agent.infer", Some("model"), Control::Plausibility),
            ("agent.train", Some("model"), Control::BitToss),
            ("agent.spawn", Some("agent"), Control::Inhibit),
        ] {
            let d = p.evaluate("a", ev, cap, None, None, 1, "t", 0.0);
            assert_eq!(d.control, ctrl, "{ev}");
            assert!(
                d.armed && d.allowed,
                "{ev} must be armed-pass while global off"
            );
        }
    }

    #[test]
    fn set_rule_enables_global_and_params_rewrite_rules() {
        let mut p = Policy::seeded();
        let mut r = Rule::named("x", Control::BitToss);
        r.event = Some("agent.train".into());
        p.set_rule(r);
        assert!(p.global_on(Control::BitToss));
        p.set_params(Some(0.9), Some("sandbox://other"));
        assert_eq!(p.bittoss_p, 0.9);
        assert!(
            p.rules
                .iter()
                .filter(|r| r.control == Control::BitToss)
                .all(|r| r.p == 0.9)
        );
        assert!(
            p.rules
                .iter()
                .filter(|r| r.control == Control::Shunt)
                .all(|r| r.shunt_to.as_deref() == Some("sandbox://other"))
        );
    }

    #[test]
    fn field_matching_is_exact() {
        let mut p = Policy::new();
        let mut r = Rule::new(Control::Skip);
        r.cap = Some("network".into());
        r.match_fields = vec![("dest".into(), "1.1.1.1".into())];
        p.set_rule(r);
        let mut fields = Map::new();
        fields.insert("dest".into(), Value::String("1.1.1.1".into()));
        assert!(
            !p.evaluate("a", "e", Some("network"), None, Some(&fields), 1, "t", 0.0)
                .allowed
        );
        let mut other = Map::new();
        other.insert("dest".into(), Value::String("8.8.8.8".into()));
        assert!(
            p.evaluate("a", "e", Some("network"), None, Some(&other), 1, "t", 0.0)
                .allowed
        );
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
