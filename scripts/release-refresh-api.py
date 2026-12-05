"""Serve the release webhook on a Unix socket behind the site's HTTPS proxy."""
import hmac
import logging
import os
from pathlib import Path
import re
import runpy
from http.server import BaseHTTPRequestHandler
from socketserver import UnixStreamServer
import sys


class Refresh(BaseHTTPRequestHandler):
    def address_string(self):
        return "website-proxy"

    def do_POST(self):
        if self.path != "/api/releases/refresh":
            return self.send_error(404)
        auth = self.headers.get("Authorization", "").encode()
        if not hmac.compare_digest(auth, self.server.auth):
            return self.send_error(401)
        size = self.headers.get("Content-Length", "")
        if not re.fullmatch(r"[1-9][0-9]?", size):
            return self.send_error(400)
        tag = self.rfile.read(int(size))
        if not re.fullmatch(rb"v[0-9]+\.[0-9]+\.[0-9]+", tag):
            return self.send_error(400)
        try:
            self.server.publish(tag.decode("ascii"))
        except Exception:
            logging.exception("Release refresh failed")
            return self.send_error(503)
        self.send_response(204)
        self.end_headers()


if __name__ == "__main__":
    script, site, socket = sys.argv[1:]
    token = os.environ["AICLAW_RELEASE_API_TOKEN"].strip()
    if len(token) < 32:
        raise ValueError("Release token must contain at least 32 characters")
    sync = runpy.run_path(script)["sync"]
    if os.path.exists(socket):
        os.unlink(socket)
    with UnixStreamServer(socket, Refresh) as server:
        os.chmod(socket, 0o666)
        server.auth = ("Bearer " + token).encode()
        server.publish = lambda tag: sync(Path(site) / "downloads", Path(site) / "index.html", tag)
        server.serve_forever()
