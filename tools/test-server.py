# Test server: directory listing + HTTP Range + Basic auth (user/pass), like a self-hosted site.
import base64, http.server, os, re, sys
ROOT = sys.argv[1]; PORT = int(sys.argv[2])
AUTH = "Basic " + base64.b64encode(b"me:secret").decode()
class H(http.server.SimpleHTTPRequestHandler):
    def __init__(s, *a, **k): super().__init__(*a, directory=ROOT, **k)
    def log_message(s, *a): pass
    def check(s):
        if s.headers.get("Authorization") != AUTH:
            s.send_response(401); s.send_header("WWW-Authenticate", 'Basic realm="x"'); s.end_headers(); return False
        return True
    def do_GET(s):
        if not s.check(): return
        path = s.translate_path(s.path)
        rng = s.headers.get("Range")
        if os.path.isfile(path) and rng:
            m = re.match(r"bytes=(\d+)-(\d*)", rng); size = os.path.getsize(path)
            a = int(m.group(1)); b = int(m.group(2)) if m.group(2) else size - 1
            s.send_response(206); s.send_header("Content-Range", f"bytes {a}-{b}/{size}")
            s.send_header("Content-Length", str(b - a + 1)); s.send_header("Accept-Ranges", "bytes"); s.end_headers()
            with open(path, "rb") as f: f.seek(a); s.wfile.write(f.read(b - a + 1))
            return
        super().do_GET()
http.server.ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
