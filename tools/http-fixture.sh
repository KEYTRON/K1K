#!/bin/sh
# The host side of the network tests: HTTP on 127.0.0.1:18791 and HTTPS on :18792
# (tools/fixture-server.py), reached as 10.0.2.2 from the guest.
#   tools/http-fixture.sh start <build-dir>
#   tools/http-fixture.sh stop  <build-dir>
set -eu
cmd=$1
dir=$2
case $cmd in
start)
    mkdir -p "$dir/httpd"
    echo K1K-NET-OK > "$dir/httpd/k1k-net.txt"
    # RFC 8032 section 7.1 fixture key; it is never a release credential.
    printf '%s' '{"k1k-demo":{"builds":{"k1k-x86_64":{"version":"0.1"}}}}' > "$dir/httpd/warp-index.json"
    printf '%s\n' 'i03jou7Hf06WSC1bKILZBDCU6ahEJneu5oR453BU6dxMRytG/P/XyZaadiydPKR7zzzF/f9yMVJZ2mihIt9hDQ==' > "$dir/httpd/warp-index.json.sig"
    mkdir -p "$dir/httpd/sub"
    echo K1K-REDIR-OK > "$dir/httpd/sub/index.html"
    # A real signed two-version WARP repository for the native warp client:
    # two genuine .warp (tar.gz) archives, a tampered copy whose digest does
    # not match the signed index, and three Ed25519-signed indexes.
    python3 - "$dir/httpd/warp-repo" <<'PYEOF'
import base64, hashlib, io, json, os, sys, tarfile

out = sys.argv[1]
os.makedirs(out, exist_ok=True)
BASE = "http://10.0.2.2:18791/warp-repo"

# --- RFC 8032 Ed25519 signing (pure python, no external dependency) ---
p = 2**255 - 19
q = 2**252 + 27742317777372353535851937790883648493
d = (-121665 * pow(121666, p - 2, p)) % p
I = pow(2, (p - 1) // 4, p)

def xrecover(y):
    xx = (y * y - 1) * pow(d * y * y + 1, p - 2, p) % p
    x = pow(xx, (p + 3) // 8, p)
    if (x * x - xx) % p != 0:
        x = (x * I) % p
    return p - x if x % 2 else x

By = 46316835694926478169428394003475163141307993866256225615783033603165251855960
Bx = 15112221349535400772501151409588531511454012693041857206046113283949847762202
B = (Bx % p, By % p, 1, Bx * By % p)

def add(P, Q):
    x1, y1, z1, t1 = P
    x2, y2, z2, t2 = Q
    a = (y1 - x1) * (y2 - x2) % p
    b = (y1 + x1) * (y2 + x2) % p
    c = t1 * 2 * d * t2 % p
    dd = z1 * 2 * z2 % p
    return ((b - a) * (dd - c) % p, (dd + c) * (b + a) % p,
            (dd - c) * (dd + c) % p, (b - a) * (b + a) % p)

def mul(P, e):
    if e == 0:
        return (0, 1, 1, 0)
    Q = mul(P, e // 2)
    Q = add(Q, Q)
    return add(Q, P) if e & 1 else Q

def encode(P):
    x, y, z, t = P
    zi = pow(z, p - 2, p)
    x, y = x * zi % p, y * zi % p
    bits = [(y >> i) & 1 for i in range(255)] + [x & 1]
    return bytes(sum(bits[i * 8 + j] << j for j in range(8)) for i in range(32))

SEED = bytes.fromhex("4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb")

def expand(seed):
    h = hashlib.sha512(seed).digest()
    a = int.from_bytes(h[:32], "little")
    a &= (1 << 254) - 8
    a |= 1 << 254
    return a, h[32:]

def sign(seed, msg):
    a, prefix = expand(seed)
    A = encode(mul(B, a))
    r = int.from_bytes(hashlib.sha512(prefix + msg).digest(), "little") % q
    R = encode(mul(B, r))
    k = int.from_bytes(hashlib.sha512(R + A + msg).digest(), "little") % q
    S = (r + k * a) % q
    return R + S.to_bytes(32, "little")

pub = encode(mul(B, expand(SEED)[0])).hex()
assert pub == "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c", pub

def write_warp(name, manifest, hello):
    path = os.path.join(out, name)
    with tarfile.open(path, "w:gz") as tar:
        m = json.dumps(manifest, separators=(",", ":")).encode()
        ti = tarfile.TarInfo("manifest.json"); ti.size = len(m)
        tar.addfile(ti, io.BytesIO(m))
        ti = tarfile.TarInfo("files/hello.txt"); ti.size = len(hello)
        tar.addfile(ti, io.BytesIO(hello))
    return path

def digest(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()

def write_index(name, version, archive, sha, size):
    doc = {"packages": {"k1k-pkg": {"name": "k1k-pkg", "builds": {
        "k1k-x86_64": {"version": version, "sha256": sha, "size": size,
                       "url": "%s/%s" % (BASE, archive)}}}}}
    raw = json.dumps(doc, separators=(",", ":")).encode()
    with open(os.path.join(out, name), "wb") as f:
        f.write(raw)
    with open(os.path.join(out, name + ".sig"), "wb") as f:
        f.write(base64.b64encode(sign(SEED, raw)) + b"\n")
    return raw

v1 = write_warp("k1k-pkg-1.0.0-k1k_x86_64.warp",
                {"name": "k1k-pkg", "version": "1.0.0",
                 "description": "K1K native WARP test package"},
                b"hello from k1k-pkg 1.0.0\n")
v2 = write_warp("k1k-pkg-2.0.0-k1k_x86_64.warp",
                {"name": "k1k-pkg", "version": "2.0.0",
                 "description": "K1K native WARP test package v2"},
                b"hello from k1k-pkg 2.0.0\n")

# Tampered copy of 2.0.0: one flipped byte, advertised with 2.0.0's digest.
bad = os.path.join(out, "k1k-pkg-bad.warp")
data = bytearray(open(v2, "rb").read())
data[len(data) // 2] ^= 0xff
open(bad, "wb").write(bytes(data))

write_index("index-v1.json", "1.0.0", os.path.basename(v1), digest(v1),
            os.path.getsize(v1))
write_index("index-v2.json", "2.0.0", os.path.basename(v2), digest(v2),
            os.path.getsize(v2))
write_index("index-bad.json", "2.0.0", "k1k-pkg-bad.warp", digest(v2),
            os.path.getsize(v2))
print("warp-repo staged in", out)
PYEOF
    # A signed service-update repository for warp-init step 2 (Desk Card #98):
    # hello-v2.bin plus two Ed25519-signed service indexes -- the current one
    # (index_version 2) and an older one (index_version 1) that rollback
    # protection must refuse.
    python3 - "$dir/httpd/svc-repo" <<'PYEOF'
import base64, hashlib, json, os, sys

out = sys.argv[1]
os.makedirs(out, exist_ok=True)
BASE = "http://10.0.2.2:18791/svc-repo"

# --- RFC 8032 Ed25519 signing (same pure-python code as warp-repo above) ---
p = 2**255 - 19
q = 2**252 + 27742317777372353535851937790883648493
d = (-121665 * pow(121666, p - 2, p)) % p
I = pow(2, (p - 1) // 4, p)

def xrecover(y):
    xx = (y * y - 1) * pow(d * y * y + 1, p - 2, p) % p
    x = pow(xx, (p + 3) // 8, p)
    if (x * x - xx) % p != 0:
        x = (x * I) % p
    return p - x if x % 2 else x

By = 46316835694926478169428394003475163141307993866256225615783033603165251855960
Bx = 15112221349535400772501151409588531511454012693041857206046113283949847762202
B = (Bx % p, By % p, 1, Bx * By % p)

def add(P, Q):
    x1, y1, z1, t1 = P
    x2, y2, z2, t2 = Q
    a = (y1 - x1) * (y2 - x2) % p
    b = (y1 + x1) * (y2 + x2) % p
    c = t1 * 2 * d * t2 % p
    dd = z1 * 2 * z2 % p
    return ((b - a) * (dd - c) % p, (dd + c) * (b + a) % p,
            (dd - c) * (dd + c) % p, (b - a) * (b + a) % p)

def mul(P, e):
    if e == 0:
        return (0, 1, 1, 0)
    Q = mul(P, e // 2)
    Q = add(Q, Q)
    return add(Q, P) if e & 1 else Q

def encode(P):
    x, y, z, t = P
    zi = pow(z, p - 2, p)
    x, y = x * zi % p, y * zi % p
    bits = [(y >> i) & 1 for i in range(255)] + [x & 1]
    return bytes(sum(bits[i * 8 + j] << j for j in range(8)) for i in range(32))

SEED = bytes.fromhex("4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb")

def expand(seed):
    h = hashlib.sha512(seed).digest()
    a = int.from_bytes(h[:32], "little")
    a &= (1 << 254) - 8
    a |= 1 << 254
    return a, h[32:]

def sign(seed, msg):
    a, prefix = expand(seed)
    A = encode(mul(B, a))
    r = int.from_bytes(hashlib.sha512(prefix + msg).digest(), "little") % q
    R = encode(mul(B, r))
    k = int.from_bytes(hashlib.sha512(R + A + msg).digest(), "little") % q
    S = (r + k * a) % q
    return R + S.to_bytes(32, "little")

pub = encode(mul(B, expand(SEED)[0])).hex()
assert pub == "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c", pub

# --- deterministic 128-byte v2 payload ---
payload = b"K1K-HELLO-V2-STAGED-UPDATE\n" + b"A" * (128 - 27)
assert len(payload) == 128
with open(os.path.join(out, "hello-v2.bin"), "wb") as f:
    f.write(payload)
sha = hashlib.sha256(payload).hexdigest()
size = len(payload)

def write_svc_index(name, index_version):
    doc = {
        "index_version": index_version,
        "expires": "2030-01-01T00:00:00Z",
        "services": {
            "hello": {
                "image": "HELLO.ELF",
                "version": "2",
                "sha256": sha,
                "size": size,
                "url": "%s/hello-v2.bin" % BASE,
            }
        },
    }
    raw = json.dumps(doc, separators=(",", ":")).encode()
    with open(os.path.join(out, name), "wb") as f:
        f.write(raw)
    with open(os.path.join(out, name + ".sig"), "wb") as f:
        f.write(base64.b64encode(sign(SEED, raw)) + b"\n")

write_svc_index("svc-index.json", 2)
write_svc_index("svc-index-old.json", 1)
print("svc-repo staged in", out)
PYEOF
    python3 "$(dirname "$0")/fixture-server.py" "$dir/httpd" > "$dir/httpd.log" 2>&1 &
    echo $! > "$dir/httpd.pid"
    # Wait until it listens.
    i=0
    while [ $i -lt 50 ]; do
        python3 -c 'import socket;socket.create_connection(("127.0.0.1",18792),0.2).close()' 2>/dev/null && exit 0
        i=$((i + 1))
        sleep 0.1
    done
    echo "http fixture did not start" >&2
    exit 1
    ;;
stop)
    if [ -f "$dir/httpd.pid" ]; then
        kill "$(cat "$dir/httpd.pid")" 2>/dev/null || true
        rm -f "$dir/httpd.pid"
    fi
    ;;
esac
