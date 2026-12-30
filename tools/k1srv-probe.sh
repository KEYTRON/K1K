#!/bin/sh
# Host-side end-to-end probe for the ring-3 k1srv HTTP/UDP server.
#   tools/k1srv-probe.sh start <build-dir> [tcp_port] [udp_port]
#   tools/k1srv-probe.sh stop  <build-dir>
# The Python child owns the PID in k1srv-probe.pid, so stop kills the actual
# poller rather than leaving a shell or a urllib request behind.
# When udp_port is given, a UDP "PING" -> "K1SRV-UDP-PONG" round-trip is
# checked in addition to the HTTP /status and /k1fs probes; omitting it keeps
# the original HTTP-only behaviour (the Makefile passes 18081 explicitly).
set -eu
cmd=${1:-}
dir=${2:-}
port=${3:-${K1SRV_PORT:-18080}}
udp_port=${4:-}
case "$cmd" in
start)
    mkdir -p "$dir"
    rm -f "$dir/k1srv-probe.ok" "$dir/k1srv-probe.pid"
    python3 - "$dir" "$port" "$udp_port" >"$dir/k1srv-probe.log" 2>&1 <<'PY' &
import json
import pathlib
import socket
import subprocess
import sys
import time
import urllib.request

build = pathlib.Path(sys.argv[1])
port = int(sys.argv[2])
udp_port = int(sys.argv[3]) if sys.argv[3] else 0
socket.setdefaulttimeout(0.5)
deadline = time.monotonic() + 85


def check_udp():
    if not udp_port:
        return
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.settimeout(0.5)
    try:
        sock.sendto(b"PING", ("127.0.0.1", udp_port))
        data, _ = sock.recvfrom(1500)
        if b"K1SRV-UDP-PONG" not in data:
            raise OSError("unexpected UDP response: %r" % data)
    finally:
        sock.close()


while time.monotonic() < deadline:
    try:
        with urllib.request.urlopen(
            f"http://127.0.0.1:{port}/status", timeout=0.5
        ) as response:
            status = response.read()
            if response.status != 200 or b"K1OS/K1K status: ok" not in status:
                raise OSError("unexpected /status response")
        with urllib.request.urlopen(
            f"http://127.0.0.1:{port}/k1fs", timeout=0.5
        ) as response:
            listing = response.read()
            if response.status != 200 or b"README.k1fs" not in listing:
                raise OSError("unexpected /k1fs response")
        metrics = json.loads(subprocess.check_output([
            "curl", "--fail", "--silent", "--show-error", "--max-time", "0.5",
            f"http://127.0.0.1:{port}/metrics",
        ]))
        if not any(socket.inet_aton(metrics["net_ip"])):
            raise OSError("unexpected network IP")
        for key in ("net_rx_packets", "net_tx_packets", "net_rx_bytes", "net_tx_bytes",
                    "net_tcp_active", "net_udp_active", "net_socket_count",
                    "k1fs_block_size", "k1fs_blocks_total", "uptime_ms"):
            if type(metrics[key]) is not int or metrics[key] <= 0:
                raise OSError(f"invalid metric {key}")
        if (type(metrics["k1fs_blocks_free"]) is not int
                or not 0 <= metrics["k1fs_blocks_free"] <= metrics["k1fs_blocks_total"]):
            raise OSError("invalid free block count")
        dmesg = subprocess.check_output([
            "curl", "--fail", "--silent", "--show-error", "--max-time", "0.5",
            "--write-out", "\n%{http_code}",
            f"http://127.0.0.1:{port}/dmesg",
        ])
        log, _, code = dmesg.rpartition(b"\n")
        if code != b"200" or b"[" not in log or not any(
            marker in log for marker in (b"k1k]", b"smp]", b"sched]", b"pmm]")
        ):
            raise OSError("unexpected /dmesg response")
        check_udp()
        (build / "k1srv-probe.ok").write_text("ok\n")
        sys.exit(0)
    except Exception:
        time.sleep(0.2)

sys.exit(1)
PY
    echo $! > "$dir/k1srv-probe.pid"
    ;;
stop)
    if [ -f "$dir/k1srv-probe.pid" ]; then
        kill "$(cat "$dir/k1srv-probe.pid")" 2>/dev/null || true
        rm -f "$dir/k1srv-probe.pid"
    fi
    ;;
*)
    echo "usage: $0 start <build-dir> [tcp_port] [udp_port] | stop <build-dir>" >&2
    exit 2
    ;;
esac
