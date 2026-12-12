"""
Drop this into any of your sites (Sports Life Hub, HumorMeAI, AISonar...) so it
reports actions UP to the central DotDNA monitor. Stdlib only.

Set two env vars / Secrets on the reporting site:
    DOTDNA_URL    = https://<your-monitor-app>.replit.app
    DOTDNA_TOKEN  = <same token as the monitor>
"""
import json
import os
import urllib.request

_URL = os.environ.get("DOTDNA_URL", "http://127.0.0.1:8787").rstrip("/")
_TOKEN = os.environ.get("DOTDNA_TOKEN", "")


def report(event, actor="site", cap=None, cpu=None, **fields):
    """Fire-and-forget a dot to the monitor. Returns the decision, or None."""
    body = json.dumps({"event": event, "actor": actor, "cap": cap,
                       "cpu": cpu, "fields": fields}).encode()
    req = urllib.request.Request(_URL + "/api/dot", data=body, method="POST")
    req.add_header("Content-Type", "application/json")
    if _TOKEN:
        req.add_header("X-DotDNA-Token", _TOKEN)
    try:
        with urllib.request.urlopen(req, timeout=2) as r:
            return json.loads(r.read())
    except Exception:
        return None   # never let monitoring break the site


if __name__ == "__main__":
    print(report("user.signup", actor="humormeai", cap="db",
                 email_domain="example.com"))
