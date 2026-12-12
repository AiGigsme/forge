#!/usr/bin/env python3
"""
dot_auto.py — the layer that makes DotDNA a real fence instead of a dashboard.

Sits on top of dotdna.py and adds the three things that turn observation into
control:

  1. AUTO-INSTRUMENTATION  wrap a callable once; every call becomes a dot.
                           You stop hand-placing dot() and can't forget one.
  2. ENFORCEMENT           the wrapper is the chokepoint. A blocked call is not
                           executed and raises DotBlocked — not a verdict the
                           caller is free to ignore.
  3. METERS                cumulative per-actor budget caps and loop/runaway
                           guards, enforced through the existing lock machinery.

Usage:
    from dot_auto import traced, meters, DotBlocked

    meters.set_default_budget(5.00)        # $5 per actor, then it's frozen
    meters.set_loop_guard(n=20, seconds=10)  # 20 identical calls / 10s -> freeze

    @traced("agent.infer", cap="model", actor="c0fi",
            cost_from=lambda r: r["usd"])
    def ask_model(prompt): ...

    ask_model("hi")   # auto-dotted, enforced, metered
"""
import functools
import threading
import time
from collections import defaultdict, deque

from dotdna import dot   # reuse the running engine/store/policy/bus


class DotBlocked(Exception):
    """Raised when a call is stopped by the fence (locked actor, skip, inhibit)."""
    def __init__(self, decision):
        super().__init__(f"dotdna blocked: {decision.control}:{decision.action}")
        self.decision = decision


def _freeze(actor):
    with dot.policy.lock:
        dot.policy.locks.add(actor)


class Meters:
    """Cumulative per-actor state that trips the existing LOCK when a cap breaks."""
    def __init__(self):
        self.cost = defaultdict(float)
        self.budget = {}                 # actor -> usd cap
        self.default_budget = None
        self.loop_n = None
        self.loop_win = 10.0
        self.events = defaultdict(deque)  # (actor,event) -> recent timestamps
        self.lock = threading.Lock()

    def set_budget(self, actor, usd):
        self.budget[actor] = usd

    def set_default_budget(self, usd):
        self.default_budget = usd

    def set_loop_guard(self, n, seconds=10.0):
        self.loop_n, self.loop_win = n, float(seconds)

    def spend(self, actor):
        return self.cost.get(actor, 0.0)

    def record(self, actor, event, cost):
        """Update meters after a call. Returns (kind, detail) if a cap tripped."""
        tripped = None
        with self.lock:
            if cost:
                self.cost[actor] += cost
                cap = self.budget.get(actor, self.default_budget)
                if cap is not None and self.cost[actor] > cap:
                    tripped = ("budget",
                               f"${self.cost[actor]:.2f} > ${cap:.2f} cap")
            if self.loop_n:
                dq = self.events[(actor, event)]
                now = time.time()
                dq.append(now)
                while dq and now - dq[0] > self.loop_win:
                    dq.popleft()
                if len(dq) >= self.loop_n:
                    tripped = ("loop",
                               f"{len(dq)}x {event} in {self.loop_win:.0f}s")
        if tripped:
            _freeze(actor)
        return tripped


meters = Meters()


def guard(event, fn=None, *, actor="agent", cap=None, cpu=None,
          cost=0.0, cost_from=None, **fields):
    """
    Run fn through the fence.

      - emits a dot BEFORE running; if the fence blocks it, fn never runs
        and DotBlocked is raised (enforcement in the chokepoint)
      - PLAUSIBILITY control -> returns the fake result, fn never runs
      - after a real run, records cost + loop into meters, which may freeze
        the actor so the NEXT call is stopped (budgets bound overshoot to one
        call, since real cost is only known after the call returns)
    """
    d = dot(event, actor=actor, cap=cap, cpu=cpu, **fields)
    if d.blocked:
        raise DotBlocked(d)
    if d.action == "faked":
        return d.result
    result = fn() if fn else None
    c = cost
    if cost_from and result is not None:
        try:
            c = float(cost_from(result))
        except Exception:
            c = cost
    meters.record(actor, event, c)
    return result


def traced(event, *, cap=None, actor="agent", cpu=None, cost_from=None):
    """Decorator form of guard(): every call to the wrapped fn is fenced."""
    def deco(fn):
        @functools.wraps(fn)
        def wrapped(*a, **kw):
            return guard(event, lambda: fn(*a, **kw),
                         actor=actor, cap=cap, cpu=cpu, cost_from=cost_from)
        return wrapped
    return deco


def wrap(callable_, event, *, cap=None, actor="agent", cost_from=None):
    """
    Wrap an existing client method so every call is fenced without touching
    call sites. e.g.  client.chat = wrap(client.chat, "agent.infer",
                                         cap="model", actor="c0fi",
                                         cost_from=lambda r: price(r.usage))
    """
    @functools.wraps(callable_)
    def wrapped(*a, **kw):
        return guard(event, lambda: callable_(*a, **kw),
                     actor=actor, cap=cap, cost_from=cost_from)
    return wrapped
