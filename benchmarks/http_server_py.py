# Fair HTTP Server Counterpart: Python 3.11 ThreadingHTTPServer (HTTP/1.1 Keep-Alive)
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlparse, parse_qs
import json

class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, format, *args):
        pass  # Disable per-request logging overhead for fair benchmark

    def do_GET(self):
        parsed = urlparse(self.path)
        if parsed.path == "/price":
            qs = parse_qs(parsed.query)
            qty = int(qs.get("qty", ["0"])[0])
            unit = int(qs.get("unit", ["0"])[0])
            body = json.dumps({"total": qty * unit}, separators=(",", ":")).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "keep-alive")
            self.end_headers()
            self.wfile.write(body)
        else:
            body = b'{"status":"ok"}'
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

if __name__ == "__main__":
    srv = ThreadingHTTPServer(("127.0.0.1", 18082), Handler)
    print("Python HTTP Server listening on http://127.0.0.1:18082", flush=True)
    srv.serve_forever()
