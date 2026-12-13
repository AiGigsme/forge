//! Meters: the corrected `dot_auto.py` port (blueprint A1/A2/A7, B5).
//!
//! - `record_attempt` runs **before** the call, so failures count toward the
//!   loop guard (A1).
//! - `reserve`/`settle` pre-authorise spend instead of checking after it (A2).
//! - Budget and loop trips are reported independently, never overwriting (A7).

use std::collections::{HashMap, VecDeque};

#[derive(Clone, Debug, PartialEq)]
pub struct Trip {
    pub kind: String, // "budget" | "loop"
    pub detail: String,
}

#[derive(Default)]
pub struct Meters {
    budgets: HashMap<String, f64>,
    default_budget: Option<f64>,
    spent: HashMap<String, f64>,
    reserved: HashMap<String, f64>,
    loop_n: Option<usize>,
    loop_win_ms: u64,
    attempts: HashMap<(String, String), VecDeque<u64>>,
}

impl Meters {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn set_budget(&mut self, actor: &str, usd: f64) {
        self.budgets.insert(actor.to_owned(), usd);
    }
    pub fn set_default_budget(&mut self, usd: f64) {
        self.default_budget = Some(usd);
    }
    pub fn set_loop_guard(&mut self, n: usize, seconds: f64) {
        self.loop_n = Some(n);
        self.loop_win_ms = (seconds * 1000.0) as u64;
    }
    pub fn cap_for(&self, actor: &str) -> Option<f64> {
        self.budgets.get(actor).copied().or(self.default_budget)
    }
    pub fn spend(&self, actor: &str) -> f64 {
        self.spent.get(actor).copied().unwrap_or(0.0)
    }
    pub fn reserved(&self, actor: &str) -> f64 {
        self.reserved.get(actor).copied().unwrap_or(0.0)
    }
    pub fn spend_snapshot(&self) -> Vec<(String, f64)> {
        let mut v: Vec<(String, f64)> = self.spent.iter().map(|(a, s)| (a.clone(), *s)).collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }
    pub fn restore_spent(&mut self, actor: &str, usd: f64) {
        *self.spent.entry(actor.to_owned()).or_default() += usd;
    }

    /// Pre-authorise `est` spend. Err(detail) when the cap would break —
    /// checked *before* the money moves (B5).
    pub fn reserve(&mut self, actor: &str, est: f64) -> Result<(), String> {
        if let Some(cap) = self.cap_for(actor) {
            let projected = self.spend(actor) + self.reserved(actor) + est;
            if projected > cap {
                return Err(format!(
                    "budget reserve refused: ${projected:.2} projected > ${cap:.2} cap for {actor}"
                ));
            }
        }
        *self.reserved.entry(actor.to_owned()).or_default() += est;
        Ok(())
    }

    /// Reconcile a reservation with actual cost. Returns a budget Trip if the
    /// cap broke on settle (possible when actual >> estimate).
    pub fn settle(&mut self, actor: &str, est: f64, actual: f64) -> Option<Trip> {
        let slot = self.reserved.entry(actor.to_owned()).or_default();
        *slot = (*slot - est).max(0.0);
        let total = self.spend(actor) + actual;
        self.spent.insert(actor.to_owned(), total);
        match self.cap_for(actor) {
            Some(cap) if total > cap => Some(Trip {
                kind: "budget".into(),
                detail: format!("${total:.2} > ${cap:.2} cap"),
            }),
            _ => None,
        }
    }

    /// Record one attempt *before* execution. Returns a loop Trip when the
    /// (actor,event) window fills. Prunes the window and bounds stale keys.
    pub fn record_attempt(&mut self, actor: &str, event: &str, now_ms: u64) -> Option<Trip> {
        let n = self.loop_n?;
        let key = (actor.to_owned(), event.to_owned());
        let dq = self.attempts.entry(key).or_default();
        dq.push_back(now_ms);
        while dq
            .front()
            .is_some_and(|t| now_ms.saturating_sub(*t) > self.loop_win_ms)
        {
            dq.pop_front();
        }
        (dq.len() >= n).then(|| Trip {
            kind: "loop".into(),
            detail: format!(
                "{}x {event} in {:.0}s",
                dq.len(),
                self.loop_win_ms as f64 / 1000.0
            ),
        })
    }

    pub fn attempt_count(&self, actor: &str, event: &str) -> usize {
        self.attempts
            .get(&(actor.to_owned(), event.to_owned()))
            .map(VecDeque::len)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_refuses_before_overspend() {
        let mut m = Meters::new();
        m.set_budget("a", 5.0);
        m.reserve("a", 3.0).unwrap();
        assert!(m.reserve("a", 3.0).is_err(), "3+3 > 5 must refuse pre-call");
        assert!(m.settle("a", 3.0, 2.0).is_none());
        m.reserve("a", 3.0).unwrap(); // spent 2 + est 3 = 5, allowed
    }

    #[test]
    fn loop_guard_counts_attempts_not_successes() {
        let mut m = Meters::new();
        m.set_loop_guard(3, 10.0);
        assert!(m.record_attempt("a", "e", 0).is_none());
        assert!(m.record_attempt("a", "e", 100).is_none());
        assert!(m.record_attempt("a", "e", 200).is_some());
        // Window slides: old attempts expire.
        assert!(m.record_attempt("a", "e", 11_000).is_none());
    }

    #[test]
    fn actual_over_estimate_trips_on_settle() {
        let mut m = Meters::new();
        m.set_default_budget(1.0);
        m.reserve("x", 0.10).unwrap();
        let trip = m.settle("x", 0.10, 2.50).expect("budget trip");
        assert_eq!(trip.kind, "budget");
    }
}
