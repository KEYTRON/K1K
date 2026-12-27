/* warp - the native K1K WARP package client (Desk Card #47).
 *
 * It is a real package manager front end for ring 3: it fetches a signed
 * index over HTTP with libk1kcurl, refuses an index whose detached Ed25519
 * signature (Monocypher, RFC 8032 fixture key) does not verify over the exact
 * received bytes, downloads the advertised .warp archive, refuses it unless its
 * BearSSL SHA-256 equals the digest the signed index promised, then inflates
 * the gzip/DEFLATE stream and walks the ustar archive into
 * /k1fs/warp/store/<pkg>-<ver>/ on the native K1FS volume. Activation is a
 * staged record plus one atomic cross-directory rename, so an interrupted
 * install never leaves a half-active package and rollback is the same swap
 * against /warp/prev.
 *
 * The service never fails the boot: with no fixture repository reachable it
 * reports "offline" and exits 0, and every check failure is logged. */
#include <stdio.h>
#include <string.h>
#include <stdint.h>
#include <stddef.h>
#include <fcntl.h>
#include <unistd.h>
#include <curl/curl.h>
#include <bearssl_hash.h>
#include "monocypher-ed25519.h"
#include <k1k.h>
#include "inflate.h"

#define IDX_CAP   4096
#define SIG_CAP   128
#define ARCH_CAP  (128u * 1024u)
#define TAR_CAP   (384u * 1024u)
#define PATH_CAP  256
#define VER_CAP   32
#define URL_CAP   160

#define ROOT      "/k1fs/warp"
#define STORE     ROOT "/store"
#define STAGING   ROOT "/staging"
#define ACTIVE    ROOT "/active"
#define PREV      ROOT "/prev"

/* RFC 8032 section 7.1 public test key - the fixture signing key, never a
 * release credential (same key warpcheck trusts). */
static const uint8_t FIXTURE_PUBKEY[32] = {
    0x3d,0x40,0x17,0xc3,0xe8,0x43,0x89,0x5a,
    0x92,0xb7,0x0a,0xa7,0x4d,0x1b,0x7e,0xbc,
    0x9c,0x98,0x2c,0xcf,0x2e,0xc4,0x96,0x8c,
    0xc0,0xcd,0x55,0xf1,0x2a,0xf4,0x66,0x0c,
};

static uint8_t arch_buf[ARCH_CAP];
static size_t  arch_len;
static uint8_t tar_buf[TAR_CAP];
static size_t  tar_len;

struct wbuf { uint8_t *data; size_t cap; size_t len; int overflow; };

static size_t collect(char *src, size_t size, size_t count, void *user) {
    struct wbuf *dst = user;
    size_t n = size * count;
    if (n > dst->cap - dst->len) { dst->overflow = 1; return 0; }
    memcpy(dst->data + dst->len, src, n);
    dst->len += n;
    return n;
}

/* Fetch a URL into a fixed buffer; 1 on success. */
static int http_get(const char *url, uint8_t *buf, size_t cap, size_t *len) {
    struct wbuf w;
    w.data = buf; w.cap = cap; w.len = 0; w.overflow = 0;
    CURL *curl = curl_easy_init();
    if (!curl) return 0;
    curl_easy_setopt(curl, CURLOPT_URL, url);
    curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, collect);
    curl_easy_setopt(curl, CURLOPT_WRITEDATA, &w);
    curl_easy_setopt(curl, CURLOPT_FAILONERROR, 1L);
    curl_easy_setopt(curl, CURLOPT_TIMEOUT, 20L);
    CURLcode rc = curl_easy_perform(curl);
    curl_easy_cleanup(curl);
    *len = w.len;
    return rc == CURLE_OK && !w.overflow;
}

static int b64val(char c) {
    if (c >= 'A' && c <= 'Z') return c - 'A';
    if (c >= 'a' && c <= 'z') return c - 'a' + 26;
    if (c >= '0' && c <= '9') return c - '0' + 52;
    if (c == '+') return 62;
    if (c == '/') return 63;
    return -1;
}

static int decode_sig(const char *in, size_t n, uint8_t sig[64]) {
    while (n && (in[n - 1] == '\n' || in[n - 1] == '\r' || in[n - 1] == ' ')) n--;
    if (n != 88) return 0;
    size_t out = 0;
    for (size_t i = 0; i < n; i += 4) {
        int a = b64val(in[i]), b = b64val(in[i + 1]);
        int c = in[i + 2] == '=' ? 0 : b64val(in[i + 2]);
        int d = in[i + 3] == '=' ? 0 : b64val(in[i + 3]);
        if (a < 0 || b < 0 || c < 0 || d < 0) return 0;
        uint32_t v = ((uint32_t)a << 18) | ((uint32_t)b << 12) | ((uint32_t)c << 6) | (uint32_t)d;
        if (out < 64) sig[out++] = (uint8_t)(v >> 16);
        if (in[i + 2] != '=' && out < 64) sig[out++] = (uint8_t)(v >> 8);
        if (in[i + 3] != '=' && out < 64) sig[out++] = (uint8_t)v;
    }
    return out == 64;
}

static void sha256_hex(const uint8_t *data, size_t len, char out[65]) {
    br_sha256_context ctx;
    uint8_t digest[32];
    br_sha256_init(&ctx);
    br_sha256_update(&ctx, data, len);
    br_sha256_out(&ctx, digest);
    static const char hex[] = "0123456789abcdef";
    for (int i = 0; i < 32; i++) {
        out[i * 2] = hex[digest[i] >> 4];
        out[i * 2 + 1] = hex[digest[i] & 15];
    }
    out[64] = '\0';
}

/* Copy the JSON string value that follows `key` inside `from` (bounded by
 * the index length). 1 on success. */
static int json_str(const char *from, size_t len, const char *key, char *out, size_t cap) {
    size_t klen = strlen(key);
    if (len < klen) return 0;
    for (size_t i = 0; i + klen <= len; i++) {
        if (memcmp(from + i, key, klen) != 0) continue;
        size_t p = i + klen;
        while (p < len && (from[p] == ' ' || from[p] == ':')) p++;
        if (p >= len || from[p] != '"') return 0;
        p++;
        size_t n = 0;
        while (p < len && from[p] != '"' && n + 1 < cap) out[n++] = from[p++];
        out[n] = '\0';
        return p < len && from[p] == '"';
    }
    return 0;
}

/* Read a whole small file through the POSIX layer; 1 on success. */
static int read_file(const char *path, uint8_t *buf, size_t cap, size_t *len) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return 0;
    ssize_t n = read(fd, buf, cap - 1);
    close(fd);
    if (n < 0) return 0;
    *len = (size_t)n;
    buf[n] = '\0';
    return 1;
}

static int write_file(const char *path, const void *data, size_t len) {
    (void)k1kc_unlink(path, strlen(path));
    return k1kc_create(path, strlen(path), data, len, 1) == 0;
}

static int ensure_dir(const char *path) {
    uint64_t size = 0;
    int is_dir = 0;
    if (k1kc_stat(path, strlen(path), &size, &is_dir) == 0) return is_dir;
    return k1kc_mkdir(path, strlen(path)) == 0;
}

static int ensure_layout(void) {
    return ensure_dir(ROOT) && ensure_dir(STORE) && ensure_dir(STAGING)
        && ensure_dir(ACTIVE) && ensure_dir(PREV);
}

struct warp_index {
    char version[VER_CAP];
    char sha256[65];
    char url[URL_CAP];
};

/* Fetch + verify a signed index. Fails closed on any signature problem. */
static int warp_fetch_verified_index(const char *url_json, const char *url_sig,
                                     struct warp_index *out) {
    static uint8_t json[IDX_CAP];
    static char sig_text[SIG_CAP];
    size_t json_len = 0, sig_len = 0;
    if (!http_get(url_json, json, sizeof json, &json_len)) return 0;
    if (!http_get(url_sig, (uint8_t *)sig_text, sizeof sig_text, &sig_len)) return 0;
    uint8_t sig[64];
    if (!decode_sig(sig_text, sig_len, sig)) return 0;
    if (crypto_ed25519_check(sig, FIXTURE_PUBKEY, json, json_len) != 0) return 0;
    const char *body = (const char *)json;
    const char *build = NULL;
    for (size_t i = 0; i + 12 <= json_len; i++)
        if (memcmp(body + i, "\"k1k-x86_64\"", 12) == 0) { build = body + i; break; }
    if (!build) return 0;
    size_t rest = json_len - (size_t)(build - body);
    memset(out, 0, sizeof *out);
    if (!json_str(build, rest, "\"version\"", out->version, sizeof out->version)) return 0;
    if (!json_str(build, rest, "\"sha256\"", out->sha256, sizeof out->sha256)) return 0;
    if (!json_str(build, rest, "\"url\"", out->url, sizeof out->url)) return 0;
    return 1;
}

static void store_dir(char *out, size_t cap, const char *pkg, const char *ver) {
    snprintf(out, cap, "%s/%s-%s", STORE, pkg, ver);
}

/* mkdir -p for a path under the store; the archive paths are already proven
 * free of ".." and absolute components by wtar_path_safe. */
static int make_parents(const char *path) {
    char tmp[PATH_CAP];
    size_t n = strlen(path);
    if (n >= sizeof tmp) return 0;
    memcpy(tmp, path, n + 1);
    for (size_t i = 1; i < n; i++) {
        if (tmp[i] != '/') continue;
        tmp[i] = '\0';
        if (!ensure_dir(tmp)) return 0;
        tmp[i] = '/';
    }
    return 1;
}

static int extract_into(const char *dir, int *saw_manifest) {
    size_t off = 0;
    struct wtar_entry e;
    *saw_manifest = 0;
    for (;;) {
        int rc = wtar_next(tar_buf, tar_len, &off, &e);
        if (rc < 0) return 0;
        if (rc == 0) break;
        char path[PATH_CAP];
        snprintf(path, sizeof path, "%s/%s", dir, e.path);
        if (!make_parents(path)) return 0;
        if (e.is_dir) {
            if (!ensure_dir(path)) return 0;
            continue;
        }
        if (!write_file(path, e.data, e.size)) return 0;
        if (strcmp(e.path, "manifest.json") == 0) *saw_manifest = 1;
    }
    return *saw_manifest;
}

/* The activation record a version leaves in /warp/active/<pkg>. */
static int stage_record(const char *pkg, const char *ver) {
    char rec[PATH_CAP];
    char stage[PATH_CAP];
    int n = snprintf(rec, sizeof rec, "%s -> %s/%s-%s (version %s)\n",
                     pkg, STORE, pkg, ver, ver);
    if (n <= 0 || (size_t)n >= sizeof rec) return 0;
    snprintf(stage, sizeof stage, "%s/%s.next", STAGING, pkg);
    if (!write_file(stage, rec, (size_t)n)) return 0;
    char active[PATH_CAP];
    snprintf(active, sizeof active, "%s/%s", ACTIVE, pkg);
    return rename(stage, active) == 0;          /* atomic cross-directory swap */
}

static int active_version(const char *pkg, char *ver, size_t cap) {
    char path[PATH_CAP];
    char buf[PATH_CAP];
    size_t len = 0;
    snprintf(path, sizeof path, "%s/%s", ACTIVE, pkg);
    if (!read_file(path, (uint8_t *)buf, sizeof buf, &len)) return 0;
    const char *p = NULL;
    for (size_t i = 0; i + 10 <= len; i++)
        if (memcmp(buf + i, "(version ", 9) == 0) { p = buf + i + 9; break; }
    if (!p) return 0;
    size_t n = 0;
    while ((size_t)(p - buf) < len && *p && *p != ')' && n + 1 < cap) ver[n++] = *p++;
    ver[n] = '\0';
    return n > 0;
}

/* Snapshot the currently active version into /warp/prev before an upgrade. */
static int snapshot_prev(const char *pkg) {
    char ver[VER_CAP];
    if (!active_version(pkg, ver, sizeof ver)) return 1;      /* nothing to keep */
    char rec[PATH_CAP];
    char path[PATH_CAP];
    int n = snprintf(rec, sizeof rec, "%s -> %s/%s-%s (version %s)\n",
                     pkg, STORE, pkg, ver, ver);
    if (n <= 0 || (size_t)n >= sizeof rec) return 0;
    snprintf(path, sizeof path, "%s/%s", PREV, pkg);
    return write_file(path, rec, (size_t)n);
}

/* 0 installed, -1 transport/index failure, -2 digest mismatch (refused),
 * -3 archive refused by the extractor. */
static int warp_install(const char *pkg, const char *url_json, const char *url_sig) {
    struct warp_index idx;
    if (!warp_fetch_verified_index(url_json, url_sig, &idx)) return -1;
    if (!http_get(idx.url, arch_buf, sizeof arch_buf, &arch_len)) return -1;
    char digest[65];
    sha256_hex(arch_buf, arch_len, digest);
    if (strcmp(digest, idx.sha256) != 0) return -2;   /* fails closed, no writes */
    if (wgz_gunzip(arch_buf, arch_len, tar_buf, sizeof tar_buf, &tar_len) != 0) return -3;
    char dir[PATH_CAP];
    store_dir(dir, sizeof dir, pkg, idx.version);
    if (!ensure_dir(dir)) return -3;
    int saw_manifest = 0;
    if (!extract_into(dir, &saw_manifest)) return -3;
    if (!snapshot_prev(pkg)) return -3;
    if (!stage_record(pkg, idx.version)) return -3;
    return 0;
}

static int warp_rollback(const char *pkg) {
    char path[PATH_CAP];
    char buf[PATH_CAP];
    size_t len = 0;
    snprintf(path, sizeof path, "%s/%s", PREV, pkg);
    if (!read_file(path, (uint8_t *)buf, sizeof buf, &len)) return 0;
    const char *p = NULL;
    for (size_t i = 0; i + 10 <= len; i++)
        if (memcmp(buf + i, "(version ", 9) == 0) { p = buf + i + 9; break; }
    if (!p) return 0;
    char ver[VER_CAP];
    size_t n = 0;
    while ((size_t)(p - buf) < len && *p && *p != ')' && n + 1 < sizeof ver) ver[n++] = *p++;
    ver[n] = '\0';
    if (!n) return 0;
    char dir[PATH_CAP];
    store_dir(dir, sizeof dir, pkg, ver);
    uint64_t size = 0;
    int is_dir = 0;
    if (k1kc_stat(dir, strlen(dir), &size, &is_dir) != 0) return 0;
    return stage_record(pkg, ver);
}

/* Read the payload of the active version's extracted file. */
static int read_active_file(const char *pkg, const char *rel, char *out, size_t cap) {
    char ver[VER_CAP];
    char path[PATH_CAP];
    if (!active_version(pkg, ver, sizeof ver)) return 0;
    snprintf(path, sizeof path, "%s/%s-%s/%s", STORE, pkg, ver, rel);
    size_t len = 0;
    return read_file(path, (uint8_t *)out, cap, &len);
}

static int expect_payload(const char *pkg, const char *want) {
    char got[128];
    if (!read_active_file(pkg, "files/hello.txt", got, sizeof got)) return 0;
    return strcmp(got, want) == 0;
}

static int expect_version(const char *pkg, const char *want) {
    char ver[VER_CAP];
    return active_version(pkg, ver, sizeof ver) && strcmp(ver, want) == 0;
}

#define REPO "http://10.0.2.2:18791/warp-repo"

int main(void) {
    char url[URL_CAP];
    static uint8_t probe[1024];
    size_t probe_len = 0;

    snprintf(url, sizeof url, "%s/index-v1.json", REPO);
    if (!http_get(url, probe, sizeof probe, &probe_len)) {
        printf("warp: offline (repo unreachable), skipping network install\n");
        return 0;
    }
    if (!ensure_layout()) {
        printf("warp: FAIL: cannot prepare /k1fs/warp layout\n");
        return 1;
    }

    char j[URL_CAP], s[URL_CAP];
    snprintf(j, sizeof j, "%s/index-v1.json", REPO);
    snprintf(s, sizeof s, "%s/index-v1.json.sig", REPO);
    int rc = warp_install("k1k-pkg", j, s);
    if (rc != 0 || !expect_version("k1k-pkg", "1.0.0")
        || !expect_payload("k1k-pkg", "hello from k1k-pkg 1.0.0\n")) {
        printf("warp: FAIL: install k1k-pkg@1.0.0 (rc %d)\n", rc);
        return 1;
    }
    printf("warp: install k1k-pkg@1.0.0 on K1FS: ok\n");

    snprintf(j, sizeof j, "%s/index-bad.json", REPO);
    snprintf(s, sizeof s, "%s/index-bad.json.sig", REPO);
    rc = warp_install("k1k-pkg", j, s);
    if (rc != -2 || !expect_version("k1k-pkg", "1.0.0")) {
        printf("warp: FAIL: tampered archive was not refused (rc %d)\n", rc);
        return 1;
    }
    printf("warp: tampered archive: refused\n");

    snprintf(j, sizeof j, "%s/index-v2.json", REPO);
    snprintf(s, sizeof s, "%s/index-v2.json.sig", REPO);
    rc = warp_install("k1k-pkg", j, s);
    if (rc != 0 || !expect_version("k1k-pkg", "2.0.0")
        || !expect_payload("k1k-pkg", "hello from k1k-pkg 2.0.0\n")) {
        printf("warp: FAIL: upgrade k1k-pkg@2.0.0 (rc %d)\n", rc);
        return 1;
    }
    printf("warp: upgrade k1k-pkg@2.0.0 on K1FS: ok\n");

    if (!warp_rollback("k1k-pkg") || !expect_version("k1k-pkg", "1.0.0")
        || !expect_payload("k1k-pkg", "hello from k1k-pkg 1.0.0\n")) {
        printf("warp: FAIL: rollback to 1.0.0\n");
        return 1;
    }
    if (!stage_record("k1k-pkg", "2.0.0") || !expect_version("k1k-pkg", "2.0.0")
        || !expect_payload("k1k-pkg", "hello from k1k-pkg 2.0.0\n")) {
        printf("warp: FAIL: reactivate 2.0.0\n");
        return 1;
    }
    printf("warp: rollback/reactivate k1k-pkg: ok\n");
    return 0;
}
