#!/usr/bin/env python3
"""A throwaway release server for scripts/e2e-update.sh (loopback only, plain http).

  update_server.py PORT DIR

Serves the files made by `cargo test -p nekoterm-core --test update_fixture -- --ignored`:
  /repos/nekoguntai-castle/nekoterm/releases/latest        -> DIR/api.json
  /repos/nekoguntai-castle/nekoterm/releases?per_page=30   -> [DIR/api.json]  (the release-candidate channel)
  /nekoguntai-castle/nekoterm/releases/download/v9.9.0/F   -> DIR/<scenario>/F
where <scenario> is the text in DIR/scenario ("good" or "bad"), read on every request; "norelease" makes
releases/latest answer 404 and the release list answer [] (as GitHub does with no published release).
Every request is appended to DIR/requests.log as "<path> UA=<user-agent> HEADERS=<names>".
"""
import http.server
import os
import sys

PORT = int(sys.argv[1])
ROOT = os.path.abspath(sys.argv[2])
API = "/repos/nekoguntai-castle/nekoterm/releases/latest"
LIST = "/repos/nekoguntai-castle/nekoterm/releases?per_page=30"
DL = "/nekoguntai-castle/nekoterm/releases/download/v9.9.0/"


class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_GET(self):
        names = ",".join(sorted(k.lower() for k in self.headers.keys()))
        with open(os.path.join(ROOT, "requests.log"), "a") as f:
            f.write("%s UA=%s HEADERS=%s\n" % (self.path, self.headers.get("User-Agent", ""), names))
        body = None
        try:
            scenario_now = open(os.path.join(ROOT, "scenario")).read().strip()
        except OSError:
            scenario_now = "good"
        if self.path == API and scenario_now == "norelease":
            # What GitHub answers when the repository has no published release.
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.send_header("Connection", "close")
            self.end_headers()
            return
        if self.path == API:
            path = os.path.join(ROOT, "api.json")
        elif self.path.startswith(DL) and "/" not in self.path[len(DL):]:
            try:
                scenario = open(os.path.join(ROOT, "scenario")).read().strip()
            except OSError:
                scenario = "good"
            path = os.path.join(ROOT, scenario, self.path[len(DL):])
        else:
            path = None
        if path and os.path.isfile(path):
            body = open(path, "rb").read()
        if self.path == LIST and scenario_now == "norelease":
            # The release list of a repository with no published release is empty, not a 404.
            body = b"[]"
        elif self.path == LIST:
            try:
                body = b"[" + open(os.path.join(ROOT, "api.json"), "rb").read() + b"]"
            except OSError:
                body = None
        if body is None:
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.send_header("Connection", "close")
            self.end_headers()
            return
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)


http.server.ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
