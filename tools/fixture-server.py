#!/usr/bin/env python3
"""The host side of the K1K network tests, on 127.0.0.1 (QEMU's user-mode
network reaches it as 10.0.2.2): plain HTTP on 18791 and HTTPS on 18792, both
serving one directory. The HTTPS certificate is the test-only one in
tools/testcert. Usage: fixture-server.py <directory>"""
import functools
import http.server
import os
import ssl
import sys
import threading

root = sys.argv[1]
here = os.path.dirname(os.path.abspath(__file__))


class Handler(http.server.SimpleHTTPRequestHandler):
    """Everything SimpleHTTPRequestHandler serves, plus /chunked: an
    HTTP/1.1 response whose body arrives in three Transfer-Encoding chunks."""

    protocol_version = "HTTP/1.1"

    def do_GET(self):
        if self.path.split("?")[0] == "/chunked":
            self.send_response(200, "OK")
            self.send_header("Content-Type", "text/plain")
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            for piece in (b"K1K-", b"CHUNKED-", b"OK\n"):
                self.wfile.write(b"%x\r\n" % len(piece) + piece + b"\r\n")
            self.wfile.write(b"0\r\n\r\n")
            self.close_connection = True
            return
        super().do_GET()


handler = functools.partial(Handler, directory=root)
handler.log_message = lambda *a, **k: None  # type: ignore

plain = http.server.ThreadingHTTPServer(("127.0.0.1", 18791), handler)
secure = http.server.ThreadingHTTPServer(("127.0.0.1", 18792), handler)
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain(os.path.join(here, "testcert", "cert.pem"), os.path.join(here, "testcert", "key.pem"))
secure.socket = ctx.wrap_socket(secure.socket, server_side=True)

threading.Thread(target=plain.serve_forever, daemon=True).start()
secure.serve_forever()
