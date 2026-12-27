#!/usr/bin/env python3
"""The host side of the K1K network tests, on 127.0.0.1 (QEMU's user-mode
network reaches it as 10.0.2.2): plain HTTP on 18791 and HTTPS on 18792, both
serving one directory. The HTTPS certificate is the test-only one in
tools/testcert. Usage: fixture-server.py <directory>"""
import functools
import http.server
import os
import socket
import ssl
import struct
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

# A tiny DNS responder for the local test zone, on 127.0.0.1:18793 (which the
# guest reaches as 10.0.2.2:18793 through QEMU's user-mode network). It answers
# A queries for k1k.test and fixture.k1k.test with 10.0.2.2, and everything else
# with NXDOMAIN.
DNS_PORT = 18793
DNS_NAMES = ("k1k.test", "fixture.k1k.test")
DNS_IP = bytes((10, 0, 2, 2))


def dns_parse(pkt):
    """(txid, qname, qtype, question bytes) of an RFC 1035 query, or None."""
    if len(pkt) < 12:
        return None
    txid, _flags, qd, _an, _ns, _ar = struct.unpack(">HHHHHH", pkt[:12])
    if qd < 1:
        return None
    off = 12
    labels = []
    while off < len(pkt):
        length = pkt[off]
        off += 1
        if length == 0:
            break
        if length & 0xC0 or off + length > len(pkt):
            return None
        labels.append(pkt[off:off + length].decode("ascii", "replace"))
        off += length
    if off + 4 > len(pkt):
        return None
    qtype, _qclass = struct.unpack(">HH", pkt[off:off + 4])
    return txid, ".".join(labels).lower(), qtype, pkt[12:off + 4]


def dns_reply(pkt):
    parsed = dns_parse(pkt)
    if parsed is None:
        return None
    txid, qname, qtype, question = parsed
    if qname in DNS_NAMES and qtype == 1:
        head = struct.pack(">HHHHHH", txid, 0x8180, 1, 1, 0, 0)
        answer = b"\xc0\x0c" + struct.pack(">HHIH", 1, 1, 60, 4) + DNS_IP
        return head + question + answer
    return struct.pack(">HHHHHH", txid, 0x8183, 1, 0, 0, 0) + question


def dns_loop():
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    try:
        sock.bind(("127.0.0.1", DNS_PORT))
    except OSError as exc:
        print("dns: cannot bind 127.0.0.1:%d (%s)" % (DNS_PORT, exc), file=sys.stderr)
        return
    while True:
        try:
            data, addr = sock.recvfrom(2048)
        except OSError:
            return
        reply = dns_reply(data)
        if reply is not None:
            try:
                sock.sendto(reply, addr)
            except OSError:
                pass


threading.Thread(target=dns_loop, daemon=True).start()
threading.Thread(target=plain.serve_forever, daemon=True).start()
secure.serve_forever()
