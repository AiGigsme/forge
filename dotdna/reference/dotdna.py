#!/usr/bin/env python3
"""
DotDNA — a plug-n-play fence monitor for your agent/machine matrix.

One file. Zero external installs (Python 3.9+ stdlib only).

  Two things it does:
    1. dot()  -> mint/carry a trace id, emit a span, get a live decision
    2. serves a real-time dashboard + collector on http://127.0.0.1:8787

  In your code:
      from dotdna import dot
      d = dot("agent.net", actor="zeus.agent1", cap="network", dest="1.2.3.4")
      if d.allowed: ...            # or use dot.guard(...) to enforce automatically

  Standalone:
      python dotdna.py            # starts dashboard + a demo dot generator
      python dotdna.py --serve    # dashboard only, no demo

  Controls (toggle each on/off from the dashboard; PASS is the always-on baseline):
      PASS         observe + log, do nothing
      SKIP         drop the action (guard.allowed = False)
      LOCK         freeze the actor; its later dots block until you release it
      INHIBIT      disable a capability tag globally while on (e.g. all "network")
      BITTOSS      probabilistically drop a fraction (chaos / rate pressure)
      SHUNT        redirect the action to an alternate target (guard.shunt_to)
      PLAUSIBILITY return a canned fake result instead of executing (guard.result)
      TAP          secondary tap & dump: mirror the full payload to a forensic table

  CPU-specific: any rule can be scoped to a `cpu`/actor field so a control only
  bites on the core/agent you point it at.
"""

import argparse
import contextvars
import json
import os
import queue
import random
import sqlite3
import threading
import time
import uuid
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

DB_PATH = os.environ.get("DOTDNA_DB", "dotdna.db")
HOST = os.environ.get("DOTDNA_HOST", "127.0.0.1")   # set 0.0.0.0 on Replit
PORT = int(os.environ.get("DOTDNA_PORT", "8787"))
# Shared secret. If unset, endpoints are OPEN (fine locally, NOT for public).
TOKEN = os.environ.get("DOTDNA_TOKEN", "")

CONTROLS = ["skip", "lock", "inhibit", "bittoss", "shunt", "plausibility", "tap"]

# trace id rides along the call chain (the "dna")
_current_trace = contextvars.ContextVar("dotdna_trace", default=None)


def _now_ms():
    return int(time.time() * 1000)


def _iso(ms):
    return datetime.fromtimestamp(ms / 1000, tz=timezone.utc).isoformat()


# --------------------------------------------------------------------------- #
#  Store: sqlite, WAL, background writer. Keeps recent spans in full + counts. #
# --------------------------------------------------------------------------- #
class Store:
    def __init__(self, path):
        self.path = path
        self._q = queue.Queue()
        self._conn = sqlite3.connect(path, check_same_thread=False)
        self._conn.execute("PRAGMA journal_mode=WAL")
        self._conn.execute("PRAGMA synchronous=NORMAL")
        self._conn.executescript(
            """
            CREATE TABLE IF NOT EXISTS spans(
                id TEXT PRIMARY KEY, trace TEXT, ts INTEGER,
                actor TEXT, event TEXT, cap TEXT, cpu TEXT,
                control TEXT, action TEXT, fields TEXT);
            CREATE TABLE IF NOT EXISTS taps(
                id TEXT PRIMARY KEY, span_id TEXT, ts INTEGER, payload TEXT);
            CREATE TABLE IF NOT EXISTS agg(
                event TEXT, action TEXT, n INTEGER,
                PRIMARY KEY(event, action));
            CREATE INDEX IF NOT EXISTS ix_spans_ts ON spans(ts);
            CREATE INDEX IF NOT EXISTS ix_spans_actor ON spans(actor);
            """
        )
        self._conn.commit()
        self._writer = threading.Thread(target=self._drain, daemon=True)
        self._writer.start()

    def _drain(self):
        while True:
            job = self._q.get()
            try:
                kind, payload = job
                if kind == "span":
                    s = payload
                    self._conn.execute(
                        "INSERT OR REPLACE INTO spans VALUES(?,?,?,?,?,?,?,?,?,?)",
                        (s["id"], s["trace"], s["ts"], s["actor"], s["event"],
                         s["cap"], s["cpu"], s["control"], s["action"],
                         json.dumps(s["fields"])),
                    )
                    self._conn.execute(
                        "INSERT INTO agg(event,action,n) VALUES(?,?,1) "
                        "ON CONFLICT(event,action) DO UPDATE SET n=n+1",
                        (s["event"], s["action"]),
                    )
                elif kind == "tap":
                    t = payload
                    self._conn.execute(
                        "INSERT OR REPLACE INTO taps VALUES(?,?,?,?)",
                        (t["id"], t["span_id"], t["ts"], json.dumps(t["payload"])),
                    )
                self._conn.commit()
            except Exception as e:  # never let the writer die
                print("dotdna store error:", e)

    def put_span(self, span):
        self._q.put(("span", span))

    def put_tap(self, tap):
        self._q.put(("tap", tap))

    def snapshot(self, limit=60):
        cur = self._conn.execute(
            "SELECT id,trace,ts,actor,event,cap,cpu,control,action,fields "
            "FROM spans ORDER BY ts DESC LIMIT ?", (limit,))
        recent = [self._row(r) for r in cur.fetchall()]
        agg = {}
        for ev, ac, n in self._conn.execute("SELECT event,action,n FROM agg"):
            agg.setdefault(ev, {})[ac] = n
        total = self._conn.execute("SELECT COUNT(*) FROM spans").fetchone()[0]
        taps = self._conn.execute("SELECT COUNT(*) FROM taps").fetchone()[0]
        return {"recent": recent, "agg": agg, "total": total, "taps": taps}

    @staticmethod
    def _row(r):
        return {"id": r[0], "trace": r[1], "ts": r[2], "actor": r[3],
                "event": r[4], "cap": r[5], "cpu": r[6], "control": r[7],
                "action": r[8], "fields": json.loads(r[9] or "{}")}


# --------------------------------------------------------------------------- #
#  Policy engine: rules -> a control. Controls are globally gated (toggle on). #
# --------------------------------------------------------------------------- #
class Policy:
    def __init__(self):
        self.enabled = {c: False for c in CONTROLS}   # everything off = pure observe
        self.params = {"bittoss": {"p": 0.25}, "shunt": {"to": "sandbox://null"}}
        self.rules = []          # each: {name, match, control, enabled}
        self.locks = set()       # actors currently frozen by LOCK
        self.lock = threading.Lock()

    def add_rule(self, name, match, control, enabled=True):
        with self.lock:
            self.rules = [r for r in self.rules if r["name"] != name]
            self.rules.append({"name": name, "match": match,
                               "control": control, "enabled": enabled})

    def _matches(self, rule, span):
        for k, v in rule["match"].items():
            fv = span.get(k, span["fields"].get(k))
            if isinstance(v, (list, tuple)):
                if fv not in v:
                    return False
            elif fv != v:
                return False
        return True

    def decide(self, span):
        """Return (control, action). action is what actually happened."""
        with self.lock:
            # a frozen actor is blocked no matter what rule says
            if span["actor"] in self.locks:
                return "lock", "blocked"
            for rule in self.rules:
                if not rule["enabled"] or not self._matches(rule, span):
                    continue
                ctrl = rule["control"]
                if not self.enabled.get(ctrl, False):
                    # control globally off -> would-have-fired, but we only log
                    return ctrl, "pass(armed)"
                return ctrl, self._apply(ctrl, span)
            return "pass", "pass"

    def _apply(self, ctrl, span):
        if ctrl == "skip":
            return "blocked"
        if ctrl == "lock":
            self.locks.add(span["actor"])
            return "blocked"
        if ctrl == "inhibit":
            return "blocked"
        if ctrl == "bittoss":
            return "blocked" if random.random() < self.params["bittoss"]["p"] else "pass"
        if ctrl == "shunt":
            return "shunted"
        if ctrl == "plausibility":
            return "faked"
        if ctrl == "tap":
            return "tapped"   # tap mirrors but still lets the action pass
        return "pass"

    def release(self, actor):
        with self.lock:
            self.locks.discard(actor)

    def state(self):
        with self.lock:
            return {"enabled": dict(self.enabled), "params": self.params,
                    "rules": list(self.rules), "locks": sorted(self.locks)}


# --------------------------------------------------------------------------- #
#  Bus: fan out live spans to SSE subscribers.                                 #
# --------------------------------------------------------------------------- #
class Bus:
    def __init__(self):
        self.subs = []
        self.lock = threading.Lock()

    def publish(self, msg):
        data = json.dumps(msg)
        with self.lock:
            dead = []
            for q in self.subs:
                try:
                    q.put_nowait(data)
                except queue.Full:
                    dead.append(q)
            for q in dead:
                self.subs.remove(q)

    def subscribe(self):
        q = queue.Queue(maxsize=1000)
        with self.lock:
            self.subs.append(q)
        return q

    def unsubscribe(self, q):
        with self.lock:
            if q in self.subs:
                self.subs.remove(q)


# --------------------------------------------------------------------------- #
#  Engine: ties dot() -> policy -> store + bus. This is the transceiver.       #
# --------------------------------------------------------------------------- #
class Decision:
    __slots__ = ("trace", "span_id", "control", "action", "shunt_to", "result")

    def __init__(self, trace, span_id, control, action, shunt_to=None, result=None):
        self.trace = trace
        self.span_id = span_id
        self.control = control
        self.action = action
        self.shunt_to = shunt_to
        self.result = result

    @property
    def allowed(self):
        return self.action in ("pass", "pass(armed)", "tapped")

    @property
    def blocked(self):
        return self.action == "blocked"

    def __repr__(self):
        return f"<Decision {self.control}:{self.action} trace={self.trace[:8]}>"


class Engine:
    def __init__(self, store, policy, bus):
        self.store = store
        self.policy = policy
        self.bus = bus

    def emit(self, event, actor="unknown", cap=None, cpu=None, **fields):
        trace = _current_trace.get() or uuid.uuid4().hex
        _current_trace.set(trace)
        span = {"id": uuid.uuid4().hex, "trace": trace, "ts": _now_ms(),
                "actor": actor, "event": event, "cap": cap, "cpu": cpu,
                "control": "pass", "action": "pass", "fields": fields}

        control, action = self.policy.decide(span)
        span["control"], span["action"] = control, action

        shunt_to = self.policy.params["shunt"]["to"] if action == "shunted" else None
        result = {"faked": True, "event": event} if action == "faked" else None

        self.store.put_span(span)
        if action == "tapped" or control == "tap":
            self.store.put_tap({"id": uuid.uuid4().hex, "span_id": span["id"],
                                "ts": span["ts"],
                                "payload": {**span, "fields": fields}})
        self.bus.publish({"type": "span", "span": span})
        return Decision(trace, span["id"], control, action, shunt_to, result)


# --------------------------------------------------------------------------- #
#  Public dot(): callable + .guard() context manager + .watch() decorator.    #
# --------------------------------------------------------------------------- #
class _Guard:
    def __init__(self, decision):
        self.d = decision

    @property
    def allowed(self):
        return self.d.allowed

    @property
    def shunt_to(self):
        return self.d.shunt_to

    @property
    def result(self):
        return self.d.result

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        return False


class Dot:
    def __init__(self):
        self.store = Store(DB_PATH)
        self.policy = Policy()
        self.bus = Bus()
        self.engine = Engine(self.store, self.policy, self.bus)
        self._seed_rules()

    def _seed_rules(self):
        # sensible starter rules; all inert until you enable the control
        self.policy.add_rule("net-not-allowlisted",
                             {"cap": "network"}, "skip", enabled=True)
        self.policy.add_rule("shell-spawn",
                             {"cap": "shell"}, "lock", enabled=True)
        self.policy.add_rule("fs-escape",
                             {"cap": "fs"}, "tap", enabled=True)

    def __call__(self, event, actor="unknown", cap=None, cpu=None, **fields):
        return self.engine.emit(event, actor=actor, cap=cap, cpu=cpu, **fields)

    def guard(self, event, actor="unknown", cap=None, cpu=None, **fields):
        return _Guard(self.engine.emit(event, actor=actor, cap=cap,
                                       cpu=cpu, **fields))

    def watch(self, event, cap=None):
        def deco(fn):
            def wrapped(*a, **kw):
                d = self.engine.emit(event, actor=fn.__name__, cap=cap)
                if not d.allowed:
                    return d.result
                return fn(*a, **kw)
            return wrapped
        return deco


dot = Dot()   # the singleton everything imports


# --------------------------------------------------------------------------- #
#  Dashboard + collector HTTP server.                                          #
# --------------------------------------------------------------------------- #
class Handler(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass  # quiet

    def _send(self, code, body, ctype="application/json"):
        b = body.encode() if isinstance(body, str) else body
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    def do_GET(self):
        if self.path == "/" or self.path.startswith("/index"):
            return self._send(200, DASHBOARD_HTML, "text/html; charset=utf-8")
        if self.path == "/api/state":
            snap = dot.store.snapshot()
            snap["policy"] = dot.policy.state()
            return self._send(200, json.dumps(snap))
        if self.path == "/stream":
            return self._stream()
        return self._send(404, json.dumps({"error": "not found"}))

    def _authed(self):
        # No token configured -> open (local dev). Token set -> header must match.
        if not TOKEN:
            return True
        supplied = (self.headers.get("X-DotDNA-Token")
                    or self.headers.get("Authorization", "").replace("Bearer ", ""))
        return supplied == TOKEN

    def do_POST(self):
        if not self._authed():
            return self._send(401, json.dumps({"error": "unauthorized"}))
        length = int(self.headers.get("Content-Length", 0))
        raw = self.rfile.read(length) if length else b"{}"
        try:
            body = json.loads(raw or b"{}")
        except Exception:
            return self._send(400, json.dumps({"error": "bad json"}))

        if self.path == "/api/control":
            name, on = body.get("name"), bool(body.get("on"))
            if name in CONTROLS:
                dot.policy.enabled[name] = on
                if name in dot.policy.params:
                    dot.policy.params[name].update(body.get("params", {}))
                return self._send(200, json.dumps({"ok": True,
                                  "state": dot.policy.state()}))
            return self._send(400, json.dumps({"error": "unknown control"}))

        if self.path == "/api/unlock":
            dot.policy.release(body.get("actor", ""))
            return self._send(200, json.dumps({"ok": True}))

        if self.path == "/api/dot":
            # remote ingest: any process / language can POST a dot
            d = dot(body.get("event", "external"),
                    actor=body.get("actor", "remote"),
                    cap=body.get("cap"), cpu=body.get("cpu"),
                    **body.get("fields", {}))
            return self._send(200, json.dumps({"trace": d.trace,
                              "control": d.control, "action": d.action}))

        return self._send(404, json.dumps({"error": "not found"}))

    def _stream(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "keep-alive")
        self.end_headers()
        q = dot.bus.subscribe()
        try:
            # prime with current policy so switches render correctly
            self.wfile.write(f"data: {json.dumps({'type':'policy','policy':dot.policy.state()})}\n\n".encode())
            self.wfile.flush()
            while True:
                try:
                    data = q.get(timeout=15)
                    self.wfile.write(f"data: {data}\n\n".encode())
                except queue.Empty:
                    self.wfile.write(b": ping\n\n")
                self.wfile.flush()
        except Exception:
            pass
        finally:
            dot.bus.unsubscribe(q)


def serve():
    srv = ThreadingHTTPServer((HOST, PORT), Handler)
    print(f"DotDNA dashboard -> http://{HOST}:{PORT}")
    srv.serve_forever()


# --------------------------------------------------------------------------- #
#  Demo generator so the dashboard lights up out of the box.                   #
# --------------------------------------------------------------------------- #
def demo_traffic():
    actors = ["zeus.agent1", "zeus.agent2", "ollama.worker", "supabase.sync"]
    events = [
        ("agent.tool_call", "tool"),
        ("agent.file_read", "fs"),
        ("agent.file_write", "fs"),
        ("agent.net", "network"),
        ("agent.infer", "model"),
        ("agent.shell", "shell"),
    ]
    cpus = ["p0", "p1", "e0", "e1"]
    while True:
        ev, cap = random.choice(events)
        dot(ev, actor=random.choice(actors), cap=cap,
            cpu=random.choice(cpus),
            dest=random.choice(["10.0.0.5", "1.1.1.1", "api.x.com"]),
            bytes=random.randint(64, 9000))
        time.sleep(random.uniform(0.15, 0.8))


DASHBOARD_HTML = r"""<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>DotDNA — fence monitor</title>
<style>
  :root{
    --bg:#07080a; --panel:#0d1014; --line:#1b2027; --line2:#262d37;
    --ink:#e7ecf2; --dim:#7d8794; --dimmer:#525b66;
    --pass:#3ba776; --block:#e0483d; --shunt:#e0a03d; --fake:#8b6ff0;
    --tap:#38bec9; --armed:#4a5563;
    --mono:"SF Mono",ui-monospace,"JetBrains Mono",Menlo,Consolas,monospace;
    --sans:"Inter",system-ui,-apple-system,"Segoe UI",sans-serif;
  }
  *{box-sizing:border-box}
  html,body{margin:0;height:100%}
  body{background:var(--bg);color:var(--ink);font-family:var(--sans);
    font-size:14px;line-height:1.45;display:flex;flex-direction:column}
  a{color:inherit}
  header{display:flex;align-items:baseline;gap:16px;padding:14px 20px;
    border-bottom:1px solid var(--line)}
  .brand{font-family:var(--mono);font-weight:600;letter-spacing:-.02em;font-size:16px}
  .brand b{color:var(--tap)}
  .sub{color:var(--dim);font-size:12.5px}
  .pulse{margin-left:auto;display:flex;align-items:center;gap:8px;
    color:var(--dim);font-family:var(--mono);font-size:12px}
  .beat{width:8px;height:8px;border-radius:50%;background:var(--pass);
    box-shadow:0 0 0 0 rgba(59,167,118,.6);animation:beat 1.6s infinite}
  @keyframes beat{0%{box-shadow:0 0 0 0 rgba(59,167,118,.5)}
    70%{box-shadow:0 0 0 7px rgba(59,167,118,0)}100%{box-shadow:0 0 0 0 rgba(59,167,118,0)}}

  .strip{display:grid;grid-template-columns:repeat(5,1fr);gap:1px;
    background:var(--line);border-bottom:1px solid var(--line)}
  .stat{background:var(--bg);padding:12px 20px}
  .stat .n{font-family:var(--mono);font-size:24px;letter-spacing:-.03em}
  .stat .l{color:var(--dim);font-size:11.5px;margin-top:2px}
  .stat.block .n{color:var(--block)} .stat.shunt .n{color:var(--shunt)}
  .stat.tap .n{color:var(--tap)}

  main{flex:1;display:grid;grid-template-columns:1fr 340px;min-height:0}
  .feedwrap{border-right:1px solid var(--line);display:flex;flex-direction:column;min-height:0}
  .feedhead{padding:10px 20px;color:var(--dim);font-size:12px;
    border-bottom:1px solid var(--line);display:flex;gap:14px;align-items:center}
  .feed{flex:1;overflow:auto;font-family:var(--mono);font-size:12.5px}
  .row{display:grid;grid-template-columns:88px 118px 1fr 96px;gap:10px;
    padding:6px 20px;border-bottom:1px solid #0f1216;white-space:nowrap;
    align-items:center}
  .row:hover{background:#0b0e12}
  .row .t{color:var(--dimmer)}
  .row .actor{color:var(--ink)}
  .row .ev{color:var(--dim);overflow:hidden;text-overflow:ellipsis}
  .row .ev .cap{color:var(--dimmer)}
  .verdict{justify-self:end;padding:1px 8px;border-radius:3px;font-size:11px;
    border:1px solid transparent}
  .v-pass{color:var(--pass);border-color:#183a2b}
  .v-blocked{color:var(--block);border-color:#3a1917;background:#150c0b}
  .v-shunted{color:var(--shunt);border-color:#3a2f17}
  .v-faked{color:var(--fake);border-color:#241b3a}
  .v-tapped{color:var(--tap);border-color:#123236}
  .v-armed{color:var(--armed);border-color:#20262e}
  .enter{animation:slidein .25s ease}
  @keyframes slidein{from{opacity:0;transform:translateY(-4px)}to{opacity:1}}

  aside{overflow:auto;padding:16px 18px}
  .ptitle{font-size:12px;color:var(--dim);margin:0 0 4px}
  .phint{font-size:11.5px;color:var(--dimmer);margin:0 0 14px}
  .ctrl{display:flex;align-items:center;gap:12px;padding:11px 0;
    border-bottom:1px solid var(--line)}
  .ctrl .meta{flex:1;min-width:0}
  .ctrl .name{font-family:var(--mono);font-size:13px}
  .ctrl .desc{color:var(--dimmer);font-size:11px;margin-top:1px}
  .sw{--w:42px;position:relative;width:var(--w);height:24px;flex:none;
    border-radius:13px;background:#1a1f27;border:1px solid var(--line2);
    cursor:pointer;transition:background .18s}
  .sw::after{content:"";position:absolute;top:2px;left:2px;width:18px;height:18px;
    border-radius:50%;background:#5b6572;transition:.18s}
  .sw.on{background:#123227;border-color:#1f5540}
  .sw.on::after{left:20px;background:var(--pass)}
  .sw.arm-block.on{background:#2a1210;border-color:#5a201b}
  .sw.arm-block.on::after{background:var(--block)}
  .sw.arm-shunt.on{background:#2a2210;border-color:#5a4a1b}
  .sw.arm-shunt.on::after{background:var(--shunt)}
  .sw.arm-tap.on{background:#0f2a2d;border-color:#1b545c}
  .sw.arm-tap.on::after{background:var(--tap)}

  .locks{margin-top:18px}
  .lock{display:flex;align-items:center;gap:10px;padding:8px 0;
    border-bottom:1px solid var(--line);font-family:var(--mono);font-size:12px}
  .lock .who{flex:1;color:var(--block)}
  .btn{font-family:var(--mono);font-size:11px;color:var(--dim);
    background:#12161b;border:1px solid var(--line2);border-radius:4px;
    padding:4px 9px;cursor:pointer}
  .btn:hover{color:var(--ink);border-color:#38424e}
  .empty{color:var(--dimmer);font-size:12px;padding:10px 0}
  @media(max-width:820px){main{grid-template-columns:1fr}
    aside{border-top:1px solid var(--line)} .strip{grid-template-columns:repeat(2,1fr)}}
</style></head>
<body>
  <header>
    <span class="brand">dot<b>DNA</b></span>
    <span class="sub">fence monitor · your matrix, your controls</span>
    <span class="pulse"><span class="beat"></span><span id="rate">0</span> dots/s</span>
  </header>

  <div class="strip">
    <div class="stat"><div class="n" id="s-total">0</div><div class="l">dots logged</div></div>
    <div class="stat"><div class="n" id="s-actors">0</div><div class="l">active actors</div></div>
    <div class="stat block"><div class="n" id="s-block">0</div><div class="l">blocked</div></div>
    <div class="stat shunt"><div class="n" id="s-shunt">0</div><div class="l">shunted / faked</div></div>
    <div class="stat tap"><div class="n" id="s-tap">0</div><div class="l">tapped</div></div>
  </div>

  <main>
    <section class="feedwrap">
      <div class="feedhead"><span>live stream</span><span id="feedcount"></span></div>
      <div class="feed" id="feed"></div>
    </section>
    <aside>
      <p class="ptitle">reactive controls</p>
      <p class="phint">Everything logs by default. Flip a control on and its rule
        starts biting. Off = armed but inert (you still see it would have fired).</p>
      <div id="controls"></div>
      <div class="locks">
        <p class="ptitle">frozen actors</p>
        <div id="locks"><div class="empty">none locked</div></div>
      </div>
    </aside>
  </main>

<script>
const DESC = {
  skip:"drop the action",
  lock:"freeze the actor until released",
  inhibit:"disable a whole capability while on",
  bittoss:"probabilistically drop a fraction",
  shunt:"redirect to an alternate target",
  plausibility:"return a fake result instead of running",
  tap:"mirror full payload to forensic store"
};
const ARM = {skip:"arm-block",lock:"arm-block",inhibit:"arm-block",
  bittoss:"arm-block",shunt:"arm-shunt",plausibility:"arm-shunt",tap:"arm-tap"};
const VCLASS = {pass:"v-pass","pass(armed)":"v-armed",blocked:"v-blocked",
  shunted:"v-shunted",faked:"v-faked",tapped:"v-tapped"};
// token from ?t=... so the dashboard can hit protected POST endpoints
const TK = new URLSearchParams(location.search).get("t") || "";
const HDR = {"Content-Type":"application/json"};
if(TK) HDR["X-DotDNA-Token"]=TK;

let total=0, blocked=0, shunted=0, tapped=0;
let actors=new Set(), win=[];

function fmtTime(ms){const d=new Date(ms);
  return d.toLocaleTimeString([], {hour12:false})+"."+String(ms%1000).padStart(3,"0");}

function addRow(s){
  total++; actors.add(s.actor); win.push(Date.now());
  const a=s.action;
  if(a==="blocked")blocked++;
  else if(a==="shunted"||a==="faked")shunted++;
  else if(a==="tapped")tapped++;

  const feed=document.getElementById("feed");
  const row=document.createElement("div");
  row.className="row enter";
  const vc=VCLASS[a]||"v-pass";
  const label=a==="pass(armed)"?"armed":a;
  row.innerHTML=
    `<span class="t">${fmtTime(s.ts)}</span>`+
    `<span class="actor">${s.actor}</span>`+
    `<span class="ev">${s.event} <span class="cap">${s.cap?("· "+s.cap):""}${s.cpu?(" · "+s.cpu):""}</span></span>`+
    `<span class="verdict ${vc}">${label}</span>`;
  feed.prepend(row);
  while(feed.childNodes.length>200) feed.removeChild(feed.lastChild);

  document.getElementById("s-total").textContent=total.toLocaleString();
  document.getElementById("s-actors").textContent=actors.size;
  document.getElementById("s-block").textContent=blocked;
  document.getElementById("s-shunt").textContent=shunted;
  document.getElementById("s-tap").textContent=tapped;
}

setInterval(()=>{const cut=Date.now()-1000; win=win.filter(t=>t>cut);
  document.getElementById("rate").textContent=win.length;},400);

function renderControls(pol){
  const box=document.getElementById("controls"); box.innerHTML="";
  Object.keys(DESC).forEach(name=>{
    const on=pol.enabled[name];
    const el=document.createElement("div"); el.className="ctrl";
    el.innerHTML=`<div class="meta"><div class="name">${name}</div>
      <div class="desc">${DESC[name]}</div></div>
      <div class="sw ${ARM[name]} ${on?"on":""}" data-c="${name}"></div>`;
    el.querySelector(".sw").onclick=e=>{
      const c=e.target.dataset.c, now=!e.target.classList.contains("on");
      fetch("/api/control",{method:"POST",headers:HDR,
        body:JSON.stringify({name:c,on:now})})
        .then(r=>r.json()).then(d=>renderControls(d.state));
    };
    box.appendChild(el);
  });
  const lb=document.getElementById("locks");
  if(!pol.locks.length){lb.innerHTML='<div class="empty">none locked</div>';}
  else{lb.innerHTML=""; pol.locks.forEach(w=>{
    const el=document.createElement("div"); el.className="lock";
    el.innerHTML=`<span class="who">${w}</span>
      <button class="btn" data-a="${w}">release</button>`;
    el.querySelector("button").onclick=()=>fetch("/api/unlock",
      {method:"POST",headers:HDR,
       body:JSON.stringify({actor:w})});
    lb.appendChild(el);
  });}
}

fetch("/api/state").then(r=>r.json()).then(st=>{
  total=st.total; renderControls(st.policy);
  document.getElementById("s-total").textContent=total.toLocaleString();
  st.recent.slice().reverse().forEach(addRow);
});

const es=new EventSource("/stream");
es.onmessage=e=>{const m=JSON.parse(e.data);
  if(m.type==="span")addRow(m.span);
  else if(m.type==="policy")renderControls(m.policy);};
</script>
</body></html>"""


def main():
    ap = argparse.ArgumentParser(description="DotDNA fence monitor")
    ap.add_argument("--serve", action="store_true",
                    help="dashboard only, no demo traffic")
    args = ap.parse_args()
    if not args.serve:
        threading.Thread(target=demo_traffic, daemon=True).start()
        print("demo traffic on (use --serve to turn it off)")
    serve()


if __name__ == "__main__":
    main()
