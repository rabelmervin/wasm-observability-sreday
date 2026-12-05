"""Fake PDF vendor that app-a calls over outgoing HTTP.

  POST /invoices               -> 201, invoice rendered
  POST /invoices?fail=slow     -> 201 after 2 s   (a slow dependency)
  POST /invoices?fail=error    -> 503             (the vendor is down)
  GET  /healthz
"""
import json
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse


class Handler(BaseHTTPRequestHandler):
    def _reply(self, status, body):
        payload = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def do_GET(self):
        if self.path == "/healthz":
            return self._reply(200, {"ok": True})
        self._reply(404, {"error": "not found"})

    def do_POST(self):
        length = int(self.headers.get("content-length") or 0)
        _ = self.rfile.read(length)
        url = urlparse(self.path)
        if url.path != "/invoices":
            return self._reply(404, {"error": "not found"})
        fail = parse_qs(url.query).get("fail", [""])[0]
        if fail == "error":
            return self._reply(503, {"error": "pdf renderer out of capacity"})
        if fail == "slow":
            time.sleep(2)
        self._reply(201, {"invoice_id": f"inv_{uuid.uuid4().hex[:8]}", "status": "rendered"})

    def log_message(self, *_):
        pass  # keep container logs quiet; this is "someone else's" service


if __name__ == "__main__":
    ThreadingHTTPServer(("0.0.0.0", 8080), Handler).serve_forever()
