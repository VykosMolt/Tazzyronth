#!/usr/bin/env python3
"""mock_webhook.py PORT LOG  -- stands in for Discord: appends each JSON body to LOG.
Answers 500 while a file named webhook.fail exists next to LOG."""
import http.server, os, sys

port, log = int(sys.argv[1]), sys.argv[2]
fail = os.path.join(os.path.dirname(os.path.abspath(log)), "webhook.fail")

class H(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        if os.path.exists(fail):
            self.send_response(500)
        else:
            with open(log, "ab") as f:
                f.write(body + b"\n")
            self.send_response(204)
        self.end_headers()

    def log_message(self, *a):
        pass

http.server.ThreadingHTTPServer(("127.0.0.1", port), H).serve_forever()
