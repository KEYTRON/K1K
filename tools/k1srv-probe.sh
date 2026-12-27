#!/bin/sh
# Host-side end-to-end probe for the ring-3 k1srv HTTP server.
#   tools/k1srv-probe.sh start <build-dir> [port]
#   tools/k1srv-probe.sh stop  <build-dir>
# The Python child owns the PID in k1srv-probe.pid, so stop kills the actual
# poller rather than leaving a shell or a urllib request behind.
set -eu
cmd=${1:-}
dir=${2:-}
port=${3:-${K1SRV_PORT:-18080}}
case "$cmd" in
start)
    mkdir -p "$dir"
    rm -f "$dir/k1srv-probe.ok" "$dir/k1srv-probe.pid"
    python3 - "$dir" "$port" >"$dir/k1srv-probe.log" 2>&1 <<'PY' &
import pathlib
import socket
import sys
import time
import urllib.request

build = pathlib.Path(sys.argv[1])
port = int(sys.argv[2])
socket.setdefaulttimeout(0.5)
deadline = time.monotonic() + 85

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
    echo "usage: $0 start <build-dir> [port] | stop <build-dir>" >&2
    exit 2
    ;;
esac
