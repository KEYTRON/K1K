/* warpinit - offline /SVC integrity verification for K1K (Desk Card #42),
 * plus step-2 online update staging with trial-boot rollback (Desk Card #98).
 *
 * Step 1 (offline, always runs):
 *   tools/warp-disk.sh stages three extra files next to the service images:
 *     /SVC/SVC.IDX     "<IMAGE> <sha256-hex> <size-bytes>" lines, sorted by name
 *     /SVC/SVC.SIG     Ed25519 signature over the exact SVC.IDX bytes, base64
 *     /SVC/PUBKEY.HEX  hex Ed25519 public key of the throwaway build key
 *   This service verifies the detached signature, proves the check bites by
 *   refusing a tampered copy of the index, then re-hashes every listed image
 *   in 4 KiB chunks and compares size and digest. Mismatches are logged and
 *   counted, never fatal: integrity failures must not block boot, and a
 *   non-zero exit would make the supervisor restart this service forever.
 *
 * Step 2 (online, when ?k1fs and ?net are granted):
 *   Checks /k1fs accessibility, runs the trial-boot rollback state machine
 *   persisted at /k1fs/warp/boot-trial.txt (a previous boot that crashed mid-
 *   trial rolls back to /k1fs/warp/prev/<svc>), then fetches the signed
 *   svc-index.json over HTTP, verifies its Ed25519 detached signature with the
 *   RFC 8032 fixture key, enforces rollback protection (monotonic
 *   index_version, RFC3339 expires vs RTC), proves the guard bites by
 *   refusing the older svc-index-old.json, and when the remote service digest
 *   differs from the local /SVC image, downloads, SHA-256-verifies and stages
 *   the update atomically into /k1fs/warp/pending/ for the next boot.
 *
 * Crypto is Monocypher Ed25519 (linked from the WARP checkout, like
 * warpcheck) and BearSSL SHA-256. No custom crypto here. Pure state-machine
 * and parsing logic lives in warpinit_trial.h so the host test can compile it
 * directly. Everything returns 0: a non-zero exit restarts the service. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <bearssl_hash.h>
#include "monocypher-ed25519.h"

#include <fcntl.h>
#include <unistd.h>
#include <sys/stat.h>
#include <curl/curl.h>
#include <k1k.h>
#include <time.h>
#include "warpinit_trial.h"

#define IDX_CAP 32768   /* static: ~80 bytes per indexed service */
#define CHUNK   4096    /* streaming read buffer for the service images */

/* Step-2 buffer sizes (static: ring 3 stack is small). */
#define NET_IDX_CAP   8192
#define NET_SIG_CAP   128
#define NET_BIN_CAP   (64u * 1024u)
#define K1FS_PATH_CAP 256
#define REPO_URL_CAP  256

#define K1FS_ROOT     "/k1fs/warp"
#define K1FS_PENDING  K1FS_ROOT "/pending"
#define K1FS_PREV     K1FS_ROOT "/prev"
#define K1FS_TRIAL    K1FS_ROOT "/boot-trial.txt"
#define K1FS_REPOS    K1FS_ROOT "/repos.json"

#define SVC_REPO_DEFAULT "http://10.0.2.2:18791/svc-repo"

static char idx_text[IDX_CAP];
static size_t idx_len;

/* Step-2 static buffers. */
static uint8_t net_json[NET_IDX_CAP];
static char    net_sig[NET_SIG_CAP];
static uint8_t net_bin[NET_BIN_CAP];

/* RFC 8032 section 7.1 test vector 2 public key - the fixture signing key,
 * same one tools/http-fixture.sh signs warp-repo and svc-repo with. Never a
 * release credential. */
static const uint8_t FIXTURE_PUBKEY[32] = {
    0x3d,0x40,0x17,0xc3,0xe8,0x43,0x89,0x5a,
    0x92,0xb7,0x0a,0xa7,0x4d,0x1b,0x7e,0xbc,
    0x9c,0x98,0x2c,0xcf,0x2e,0xc4,0x96,0x8c,
    0xc0,0xcd,0x55,0xf1,0x2a,0xf4,0x66,0x0c,
};

/* Read a whole small text file into buf (NUL-terminated); 0 or -1. */
static int read_small(const char *path, char *buf, size_t cap, size_t *out_len) {
    FILE *f = fopen(path, "r");
    if (!f) return -1;
    size_t n = fread(buf, 1, cap - 1, f);
    int extra = fgetc(f);           /* refuse a file that does not fit */
    fclose(f);
    if (extra != EOF) return -1;
    buf[n] = '\0';
    *out_len = n;
    return 0;
}

static int hexval(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

/* Exactly 64 hex chars (plus trailing whitespace) into 32 bytes. */
static int decode_hex32(const char *hex, uint8_t out[32]) {
    size_t n = strlen(hex);
    while (n && (hex[n - 1] == '\n' || hex[n - 1] == '\r' || hex[n - 1] == ' ')) n--;
    if (n != 64) return 0;
    for (size_t i = 0; i < 32; i++) {
        int hi = hexval(hex[2 * i]), lo = hexval(hex[2 * i + 1]);
        if (hi < 0 || lo < 0) return 0;
        out[i] = (uint8_t)((hi << 4) | lo);
    }
    return 1;
}

static int b64val(char c) {
    if (c >= 'A' && c <= 'Z') return c - 'A';
    if (c >= 'a' && c <= 'z') return c - 'a' + 26;
    if (c >= '0' && c <= '9') return c - '0' + 52;
    if (c == '+') return 62;
    if (c == '/') return 63;
    return -1;
}

/* The format `warp sign` writes: 88 base64 chars for the 64-byte signature. */
static int decode_sig(const char *in, uint8_t sig[64]) {
    size_t n = strlen(in), out = 0;
    while (n && (in[n - 1] == '\n' || in[n - 1] == '\r' || in[n - 1] == ' ')) n--;
    if (n != 88) return 0;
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

static int index_verifies(const uint8_t pub[32], const char *sig_text) {
    uint8_t sig[64];
    return decode_sig(sig_text, sig)
        && crypto_ed25519_check(sig, pub, (const uint8_t *)idx_text, idx_len) == 0;
}

/* Hash /SVC/<image> in CHUNK-byte reads and compare size and digest with the
   index line. Returns 1 on match, 0 on any mismatch (logged here). */
static int verify_image(const char *image, const uint8_t want_digest[32],
                        unsigned long want_size) {
    char path[32];
    snprintf(path, sizeof path, "/SVC/%s", image);
    FILE *f = fopen(path, "r");
    if (!f) {
        printf("warp-init: %s: missing or unreadable\n", image);
        return 0;
    }
    br_sha256_context ctx;
    br_sha256_init(&ctx);
    unsigned char buf[CHUNK];
    unsigned long total = 0;
    size_t n;
    while ((n = fread(buf, 1, sizeof buf, f)) > 0) {
        br_sha256_update(&ctx, buf, n);
        total += n;
    }
    fclose(f);
    if (total != want_size) {
        printf("warp-init: %s: size mismatch (index %lu, actual %lu)\n",
               image, want_size, total);
        return 0;
    }
    uint8_t digest[32];
    br_sha256_out(&ctx, digest);
    if (memcmp(digest, want_digest, 32) != 0) {
        printf("warp-init: %s: sha256 mismatch\n", image);
        return 0;
    }
    return 1;
}

/* ===================== step 2: online + staging + trial boot ===================== */

struct wbuf { uint8_t *data; size_t cap; size_t len; int overflow; };

static size_t collect(char *src, size_t size, size_t count, void *user) {
    struct wbuf *dst = user;
    size_t n = size * count;
    if (n > dst->cap - dst->len) { dst->overflow = 1; return 0; }
    memcpy(dst->data + dst->len, src, n);
    dst->len += n;
    return n;
}

/* Fetch a URL into a fixed buffer; 1 on success, 0 on any transport error. */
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

/* Hash a local file (POSIX layer routes /k1fs and /SVC) into hex digest. */
static int sha256_file_hex(const char *path, char out[65], uint64_t *out_size) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return 0;
    br_sha256_context ctx;
    br_sha256_init(&ctx);
    uint8_t buf[CHUNK];
    uint64_t total = 0;
    ssize_t n;
    while ((n = read(fd, buf, sizeof buf)) > 0) {
        br_sha256_update(&ctx, buf, (size_t)n);
        total += (uint64_t)n;
    }
    close(fd);
    if (n < 0) return 0;
    uint8_t digest[32];
    br_sha256_out(&ctx, digest);
    static const char hex[] = "0123456789abcdef";
    for (int i = 0; i < 32; i++) {
        out[i * 2] = hex[digest[i] >> 4];
        out[i * 2 + 1] = hex[digest[i] & 15];
    }
    out[64] = '\0';
    if (out_size) *out_size = total;
    return 1;
}

/* Read a whole small file through the POSIX layer; 1 on success. */
static int read_file_posix(const char *path, uint8_t *buf, size_t cap, size_t *len) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return 0;
    ssize_t n = read(fd, buf, cap - 1);
    close(fd);
    if (n < 0) return 0;
    *len = (size_t)n;
    buf[n] = '\0';
    return 1;
}

static int write_file_k1fs(const char *path, const void *data, size_t len) {
    (void)k1kc_unlink(path, strlen(path));
    return k1kc_create(path, strlen(path), data, len, 1) == 0;
}

static int ensure_dir_k1fs(const char *path) {
    uint64_t size = 0;
    int is_dir = 0;
    if (k1kc_stat(path, strlen(path), &size, &is_dir) == 0) return is_dir;
    return k1kc_mkdir(path, strlen(path)) == 0;
}

/* Check whether /k1fs is reachable at all (the ?k1fs capability was granted
 * and the k1fs service is up). */
static int k1fs_available(void) {
    uint64_t size = 0;
    int is_dir = 0;
    return k1kc_stat("/k1fs", 5, &size, &is_dir) == 0 && is_dir;
}

/* Resolve the svc-repo base URL: optional /k1fs/warp/repos.json override,
 * otherwise the fixture default. */
static void repo_base_url(char out[REPO_URL_CAP]) {
    snprintf(out, REPO_URL_CAP, "%s", SVC_REPO_DEFAULT);
    static char repos[512];
    size_t len = 0;
    if (!read_file_posix(K1FS_REPOS, (uint8_t *)repos, sizeof repos, &len)) return;
    char url[REPO_URL_CAP];
    if (wart_json_str(repos, len, "\"url\"", url, sizeof url) && url[0]) {
        snprintf(out, REPO_URL_CAP, "%s", url);
    }
}

/* Fetch + Ed25519-verify a signed JSON document from the svc-repo.
 * Returns 1 on success (json_buf/json_len filled), 0 on any failure. */
static int fetch_verified_index(const char *base, const char *name,
                                uint8_t *json_buf, size_t json_cap, size_t *json_len) {
    char url[REPO_URL_CAP + 64];
    size_t sig_len = 0;

    snprintf(url, sizeof url, "%s/%s", base, name);
    if (!http_get(url, json_buf, json_cap, json_len)) return 0;
    snprintf(url, sizeof url, "%s/%s.sig", base, name);
    if (!http_get(url, (uint8_t *)net_sig, sizeof net_sig, &sig_len)) return 0;
    net_sig[sig_len < sizeof net_sig ? sig_len : sizeof net_sig - 1] = '\0';

    uint8_t sig[64];
    if (!decode_sig(net_sig, sig)) return 0;
    return crypto_ed25519_check(sig, FIXTURE_PUBKEY, json_buf, *json_len) == 0;
}

/* The trial-boot state machine, driven off /k1fs/warp/boot-trial.txt.
 * Returns the state this boot should operate in. */
static enum wart_state trial_boot_step(void) {
    static char buf[512];
    size_t len = 0;
    struct wart_record rec;

    if (!read_file_posix(K1FS_TRIAL, (uint8_t *)buf, sizeof buf, &len)) {
        /* No record: first boot, nothing staged. */
        return WART_IDLE;
    }
    if (!wart_parse_record(buf, len, &rec)) {
        printf("warp-init: malformed %s, ignoring\n", K1FS_TRIAL);
        return WART_IDLE;
    }

    enum wart_state next = wart_boot_transition(rec.state, wart_is_core(rec.service));
    if (next == rec.state) return rec.state;

    if (next == WART_ROLLED_BACK) {
        /* The previous boot crashed mid-trial. Restore the previous image. */
        printf("warp-init: trial boot of %s crashed, rolling back\n", rec.service);
        char prev_path[K1FS_PATH_CAP];
        char pend_path[K1FS_PATH_CAP];
        snprintf(prev_path, sizeof prev_path, "%s/%s", K1FS_PREV, rec.service);
        snprintf(pend_path, sizeof pend_path, "%s/%s", K1FS_PENDING, rec.service);
        uint64_t size = 0;
        int is_dir = 0;
        if (k1kc_stat(prev_path, strlen(prev_path), &size, &is_dir) == 0 && !is_dir) {
            /* Restore prev back over the pending slot (atomic rename within k1fs). */
            (void)k1kc_unlink(pend_path, strlen(pend_path));
            (void)k1kc_rename(prev_path, strlen(prev_path), pend_path, strlen(pend_path));
        }
        rec.state = WART_ROLLED_BACK;
        char out[512];
        size_t n = wart_serialize_record(&rec, out, sizeof out);
        if (n) write_file_k1fs(K1FS_TRIAL, out, n);
        printf("warp-init: trial-boot rollback of %s: done\n", rec.service);
        return WART_ROLLED_BACK;
    }

    if (next == WART_TRIAL) {
        /* pending -> trial: this boot runs the staged update. */
        rec.state = WART_TRIAL;
        char out[512];
        size_t n = wart_serialize_record(&rec, out, sizeof out);
        if (n) write_file_k1fs(K1FS_TRIAL, out, n);
        printf("warp-init: trial boot of %s (v%llu) started\n",
               rec.service, (unsigned long long)rec.version);
        return WART_TRIAL;
    }

    return rec.state;
}

/* Deterministic self-check of the rollback guard: simulate an uncommitted
 * trial boot of the core service `net` and verify the transition rolls back. */
static int trial_guard_selfcheck(void) {
    struct wart_record sim;
    memset(&sim, 0, sizeof sim);
    sim.state = WART_TRIAL;
    sim.version = 2;
    snprintf(sim.service, sizeof sim.service, "net");
    snprintf(sim.sha256, sizeof sim.sha256, "%064d", 0);

    enum wart_state next = wart_boot_transition(sim.state, wart_is_core(sim.service));
    if (next != WART_ROLLED_BACK) return 0;
    if (!wart_is_core("net") || !wart_is_core("fs") || !wart_is_core("blk") ||
        !wart_is_core("warpinit")) return 0;
    if (wart_is_core("hello")) return 0;
    return 1;
}

/* Step-2 entry point. Always returns (never fails the boot). */
static void step2_online(void) {
    char base[REPO_URL_CAP];
    char url[REPO_URL_CAP + 64];
    size_t json_len = 0;

    /* --- /k1fs accessibility --- */
    if (!k1fs_available()) {
        printf("warp-init: /k1fs unavailable, step 2 skipped\n");
        return;
    }
    if (!ensure_dir_k1fs(K1FS_ROOT) || !ensure_dir_k1fs(K1FS_PENDING) ||
        !ensure_dir_k1fs(K1FS_PREV)) {
        printf("warp-init: cannot prepare /k1fs/warp layout, step 2 skipped\n");
        return;
    }

    /* --- trial-boot state machine (crash recovery + pending -> trial) --- */
    enum wart_state boot_state = trial_boot_step();

    /* --- deterministic self-check of the rollback guard --- */
    if (trial_guard_selfcheck()) {
        printf("warp-init: trial-boot rollback guard: ok\n");
    } else {
        printf("warp-init: trial-boot rollback guard: FAIL\n");
    }

    /* If we just rolled back or are mid-trial, still try the online check
     * below; the state machine already persisted the transition. */
    (void)boot_state;

    /* --- online signed index check --- */
    repo_base_url(base);

    /* Probe: if the repo is unreachable, we are offline. Never fail boot. */
    snprintf(url, sizeof url, "%s/svc-index.json", base);
    if (!http_get(url, net_json, sizeof net_json, &json_len)) {
        printf("warp-init: online check skipped (offline)\n");
        return;
    }

    /* Verify detached Ed25519 signature over the fetched svc-index.json. */
    {
        size_t sig_len = 0;
        uint8_t sig[64];
        snprintf(url, sizeof url, "%s/svc-index.json.sig", base);
        if (!http_get(url, (uint8_t *)net_sig, sizeof net_sig, &sig_len)) {
            printf("warp-init: online index signature: REFUSED\n");
            return;
        }
        net_sig[sig_len < sizeof net_sig ? sig_len : sizeof net_sig - 1] = '\0';
        if (!decode_sig(net_sig, sig) ||
            crypto_ed25519_check(sig, FIXTURE_PUBKEY, net_json, json_len) != 0) {
            printf("warp-init: online index signature: REFUSED\n");
            return;
        }
    }
    printf("warp-init: online signed svc-index.json: ok\n");

    struct wart_index idx;
    if (!wart_parse_index((const char *)net_json, json_len, &idx)) {
        printf("warp-init: cannot parse online svc-index.json\n");
        return;
    }

    /* --- rollback protection on the fresh index --- */
    int64_t now = (int64_t)time(NULL);
    /* Local version: the last committed/staged index version we know of. */
    uint64_t local_version = 0;
    {
        static char tbuf[512];
        size_t tlen = 0;
        struct wart_record trec;
        if (read_file_posix(K1FS_TRIAL, (uint8_t *)tbuf, sizeof tbuf, &tlen) &&
            wart_parse_record(tbuf, tlen, &trec)) {
            local_version = trec.version;
        }
    }
    if (!wart_check_rollback(idx.index_version, idx.expires, local_version, now)) {
        printf("warp-init: online index rollback/expired: refused\n");
        return;
    }

    /* --- prove the rollback guard bites: the old index must be refused --- */
    {
        size_t old_len = 0;
        static uint8_t old_json[NET_IDX_CAP];
        if (fetch_verified_index(base, "svc-index-old.json", old_json, sizeof old_json, &old_len)) {
            struct wart_index old_idx;
            if (wart_parse_index((const char *)old_json, old_len, &old_idx)) {
                if (!wart_check_rollback(old_idx.index_version, old_idx.expires,
                                         idx.index_version, now)) {
                    printf("warp-init: rollback index: refused\n");
                } else {
                    printf("warp-init: rollback index: ACCEPTED (guard failed)\n");
                }
            }
        }
    }

    /* --- compare remote hello digest against the local /SVC image --- */
    char local_hex[65];
    uint64_t local_size = 0;
    int have_local = sha256_file_hex("/SVC/HELLO.ELF", local_hex, &local_size);

    if (have_local && wart_hex_eq(local_hex, idx.hello.sha256)) {
        printf("warp-init: hello up to date (v%s)\n", idx.hello.version);
        return;
    }

    /* --- digest differs: download, verify, stage atomically --- */
    size_t bin_len = 0;
    if (!http_get(idx.hello.url, net_bin, sizeof net_bin, &bin_len)) {
        printf("warp-init: download %s failed\n", idx.hello.url);
        return;
    }
    char bin_hex[65];
    sha256_hex(net_bin, bin_len, bin_hex);
    if (!wart_hex_eq(bin_hex, idx.hello.sha256)) {
        printf("warp-init: downloaded image sha256 mismatch: refused\n");
        return;
    }
    if (bin_len != idx.hello.size) {
        printf("warp-init: downloaded image size mismatch: refused\n");
        return;
    }

    /* Snapshot the current local image into prev/ before staging. */
    if (have_local) {
        char prev_path[K1FS_PATH_CAP];
        snprintf(prev_path, sizeof prev_path, "%s/hello", K1FS_PREV);
        int fd = open("/SVC/HELLO.ELF", O_RDONLY);
        if (fd >= 0) {
            static uint8_t snapshot[NET_BIN_CAP];
            ssize_t n = read(fd, snapshot, sizeof snapshot);
            close(fd);
            if (n > 0) write_file_k1fs(prev_path, snapshot, (size_t)n);
        }
    }

    /* Stage the new image atomically into pending/. */
    char stage_tmp[K1FS_PATH_CAP];
    char stage_final[K1FS_PATH_CAP];
    snprintf(stage_tmp, sizeof stage_tmp, "%s/.HELLO.ELF.tmp", K1FS_PENDING);
    snprintf(stage_final, sizeof stage_final, "%s/HELLO.ELF", K1FS_PENDING);
    if (!write_file_k1fs(stage_tmp, net_bin, bin_len)) {
        printf("warp-init: stage write failed\n");
        return;
    }
    (void)k1kc_unlink(stage_final, strlen(stage_final));
    if (k1kc_rename(stage_tmp, strlen(stage_tmp), stage_final, strlen(stage_final)) != 0) {
        printf("warp-init: stage rename failed\n");
        return;
    }

    /* Persist the trial-boot record: pending for the next boot. */
    struct wart_record rec;
    memset(&rec, 0, sizeof rec);
    rec.state = WART_PENDING;
    rec.version = idx.index_version;
    snprintf(rec.service, sizeof rec.service, "hello");
    snprintf(rec.sha256, sizeof rec.sha256, "%s", idx.hello.sha256);
    char rec_buf[512];
    size_t rec_len = wart_serialize_record(&rec, rec_buf, sizeof rec_buf);
    if (rec_len) write_file_k1fs(K1FS_TRIAL, rec_buf, rec_len);

    printf("warp-init: staged update hello (v%s) for next boot: ok\n", idx.hello.version);
}

int main(void) {
    char pub_hex[128], sig_text[128];
    size_t pub_len, sig_len;
    uint8_t pub[32];

    /* ---- step 1: offline /SVC integrity (Desk Card #42) ---- */
    if (read_small("/SVC/PUBKEY.HEX", pub_hex, sizeof pub_hex, &pub_len) != 0 ||
        read_small("/SVC/SVC.SIG", sig_text, sizeof sig_text, &sig_len) != 0 ||
        read_small("/SVC/SVC.IDX", idx_text, sizeof idx_text, &idx_len) != 0) {
        printf("warp-init: cannot read /SVC/PUBKEY.HEX, /SVC/SVC.SIG or /SVC/SVC.IDX\n");
        return 0;   /* logged, not fatal: a non-zero exit restarts the service */
    }
    if (!decode_hex32(pub_hex, pub)) {
        printf("warp-init: /SVC/PUBKEY.HEX is not a 32-byte hex key\n");
        return 0;
    }
    if (!index_verifies(pub, sig_text)) {
        printf("warp-init: signed /SVC/SVC.IDX: REFUSED\n");
        return 0;
    }
    printf("warp-init: signed /SVC/SVC.IDX: ok\n");

    /* Self-check: flip one byte of the signed index; Ed25519 must refuse. */
    char saved = idx_text[0];
    idx_text[0] ^= 1;
    int tampered_passed = index_verifies(pub, sig_text);
    idx_text[0] = saved;
    if (tampered_passed) {
        printf("warp-init: tampered index: ACCEPTED\n");
        return 0;
    }
    printf("warp-init: tampered index: refused\n");

    /* Verify every indexed image. The index is parsed in place, after the
       signature check, which ran over the exact original bytes. */
    unsigned total = 0, ok = 0, mismatches = 0;
    for (char *line = idx_text; *line;) {
        char *nl = strchr(line, '\n');
        if (nl) *nl = '\0';
        char *next = nl ? nl + 1 : line + strlen(line);
        if (*line) {
            total++;
            char *sp1 = strchr(line, ' ');
            char *sp2 = sp1 ? strchr(sp1 + 1, ' ') : NULL;
            if (!sp1 || !sp2) {
                printf("warp-init: malformed index line: \"%s\"\n", line);
                mismatches++;
            } else {
                *sp1 = '\0';
                *sp2 = '\0';
                uint8_t want_digest[32];
                if (!decode_hex32(sp1 + 1, want_digest)) {
                    printf("warp-init: malformed index line for %s\n", line);
                    mismatches++;
                } else if (verify_image(line, want_digest,
                                        strtoul(sp2 + 1, NULL, 10))) {
                    ok++;
                } else {
                    mismatches++;
                }
            }
        }
        line = next;
    }
    printf("warp-init: verified %u/%u services (%u mismatches)\n", ok, total, mismatches);

    /* ---- step 2: online check, staging, trial-boot rollback (Desk Card #98) ---- */
    step2_online();

    return 0;   /* always: the supervisor restarts non-zero exits forever */
}
