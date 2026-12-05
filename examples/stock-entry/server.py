"""Mock stock-entry app for testing Voice Browser against a select2 form.

    python3 examples/stock-entry/server.py [port]

Serves the form at http://127.0.0.1:8765/, answers select2's title search at
/api/titles?q=..., and appends each saved entry to examples/stock-entry/entries.jsonl.
"""

import json
import sys
import time
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

HERE = Path(__file__).parent
ENTRIES = HERE / "entries.jsonl"
TITLES = [
    ("FAN1", "Fantastic Four (1961)"),
    ("FAN2", "Fantastic Four (1998)"),
    ("FAN3", "Fantastic Four Unlimited"),
    ("FAN4", "Fantastic Four Annual"),
    ("ASM1", "Amazing Spider-Man (1963)"),
    ("ASM2", "Amazing Spider-Man (1999)"),
    ("BAT1", "Batman (1940)"),
    ("DET1", "Detective Comics (1937)"),
    ("XME1", "X-Men (1963)"),
    ("UXM1", "Uncanny X-Men (1981)"),
    ("HUL1", "Incredible Hulk (1968)"),
    ("SAG1", "Saga (2012)"),
]


def norm(s: str) -> str:
    return "".join(c for c in s.lower() if c.isalnum())


class Handler(SimpleHTTPRequestHandler):
    def __init__(self, *a, **kw):
        super().__init__(*a, directory=str(HERE), **kw)

    def log_message(self, fmt, *args):
        sys.stderr.write("[stock] " + fmt % args + "\n")

    def send_json(self, obj, status=200):
        body = json.dumps(obj).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        url = urlparse(self.path)
        if url.path == "/api/titles":
            q = norm(parse_qs(url.query).get("q", [""])[0])
            time.sleep(0.25)  # a real server's round trip
            hits = [
                {"id": code, "text": f"{code} · {name}"}
                for code, name in TITLES
                if q and (norm(code).startswith(q) or q in norm(name))
            ]
            return self.send_json({"results": hits})
        if url.path == "/api/entries":
            rows = [json.loads(l) for l in ENTRIES.read_text().splitlines()] if ENTRIES.exists() else []
            return self.send_json(rows)
        return super().do_GET()

    def do_POST(self):
        if urlparse(self.path).path != "/api/entries":
            return self.send_json({"error": "not found"}, 404)
        entry = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        missing = [k for k in ("title", "issue", "grade", "price") if not str(entry.get(k, "")).strip()]
        if missing:
            return self.send_json({"error": "missing " + ", ".join(missing)}, 400)
        with ENTRIES.open("a") as f:
            f.write(json.dumps(entry) + "\n")
        return self.send_json({"ok": True})


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8765
    print(f"stock entry form on http://127.0.0.1:{port}/", flush=True)
    ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
