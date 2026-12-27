/* warpinit_trial.h - pure, host-testable logic for warp-init step 2 (online).
 *
 * Everything here is freestanding C with no I/O and no crypto: the trial-boot
 * state machine record (parse/serialize/transition), the core-service list,
 * svc-index.json field extraction, RFC3339 timestamp parsing and the rollback
 * protection check. warpinit.c drives the actual fetch/verify/stage I/O around
 * these helpers; libc/tests/warpinit-test.c compiles this header directly on
 * the host with cc. Header-only so user/c/warpinit/ keeps a single .c file. */
#ifndef WARPINIT_TRIAL_H
#define WARPINIT_TRIAL_H

#include <stdint.h>
#include <stddef.h>
#include <string.h>

/* ---- trial-boot state machine (persisted at /k1fs/warp/boot-trial.txt) ---- */

enum wart_state {
    WART_IDLE = 0,
    WART_PENDING,      /* update staged, not yet tried */
    WART_TRIAL,        /* this boot is running the staged update */
    WART_ROLLED_BACK,  /* a previous trial boot crashed; prev was restored */
    WART_COMMITTED,    /* trial boot verified core services; update accepted */
};

struct wart_record {
    enum wart_state state;
    uint64_t version;
    char service[64];
    char sha256[65];   /* lowercase hex, NUL-terminated */
};

static const char *wart_state_str(enum wart_state s) {
    switch (s) {
    case WART_IDLE:        return "idle";
    case WART_PENDING:     return "pending";
    case WART_TRIAL:       return "trial";
    case WART_ROLLED_BACK: return "rolled_back";
    case WART_COMMITTED:   return "committed";
    }
    return "idle";
}

static int wart_state_from_str(const char *s, size_t n, enum wart_state *out) {
    if (n == 4 && memcmp(s, "idle", 4) == 0)       { *out = WART_IDLE; return 1; }
    if (n == 7 && memcmp(s, "pending", 7) == 0)    { *out = WART_PENDING; return 1; }
    if (n == 5 && memcmp(s, "trial", 5) == 0)      { *out = WART_TRIAL; return 1; }
    if (n == 11 && memcmp(s, "rolled_back", 11) == 0) { *out = WART_ROLLED_BACK; return 1; }
    if (n == 9 && memcmp(s, "committed", 9) == 0)  { *out = WART_COMMITTED; return 1; }
    return 0;
}

/* Core services: a crashed trial boot of one of these must roll back. */
static const char *const WART_CORE_SERVICES[] = { "fs", "blk", "net", "warpinit" };
#define WART_CORE_COUNT 4

static int wart_is_core(const char *service) {
    for (size_t i = 0; i < WART_CORE_COUNT; i++)
        if (strcmp(service, WART_CORE_SERVICES[i]) == 0) return 1;
    return 0;
}

/* Find the value that follows `key=` on its own line within [text, text+len).
 * Returns the value length (without newline) or 0 when absent. */
static size_t wart_kv_find(const char *text, size_t len, const char *key,
                           const char **val_out) {
    size_t klen = strlen(key);
    size_t pos = 0;
    while (pos < len) {
        size_t eol = pos;
        while (eol < len && text[eol] != '\n') eol++;
        if (eol - pos > klen && memcmp(text + pos, key, klen) == 0 &&
            text[pos + klen] == '=') {
            *val_out = text + pos + klen + 1;
            return eol - (pos + klen + 1);
        }
        pos = eol + 1;
    }
    return 0;
}

/* Parse a boot-trial.txt buffer into `out`. Returns 1 on success. */
static int wart_parse_record(const char *text, size_t len, struct wart_record *out) {
    const char *val;
    size_t n;
    memset(out, 0, sizeof *out);
    out->state = WART_IDLE;

    n = wart_kv_find(text, len, "state", &val);
    if (!n || !wart_state_from_str(val, n, &out->state)) return 0;

    n = wart_kv_find(text, len, "version", &val);
    if (n) {
        uint64_t v = 0;
        for (size_t i = 0; i < n; i++) {
            if (val[i] < '0' || val[i] > '9') return 0;
            v = v * 10 + (uint64_t)(val[i] - '0');
        }
        out->version = v;
    }

    n = wart_kv_find(text, len, "service", &val);
    if (n && n < sizeof out->service) {
        memcpy(out->service, val, n);
        out->service[n] = '\0';
    }

    n = wart_kv_find(text, len, "sha256", &val);
    if (n && n < sizeof out->sha256) {
        memcpy(out->sha256, val, n);
        out->sha256[n] = '\0';
    }
    return 1;
}

/* Serialize `rec` into boot-trial.txt format. Returns bytes written (no NUL). */
static size_t wart_serialize_record(const struct wart_record *rec, char *out, size_t cap) {
    int n = snprintf(out, cap, "state=%s\nversion=%llu\nservice=%s\nsha256=%s\n",
                     wart_state_str(rec->state),
                     (unsigned long long)rec->version,
                     rec->service, rec->sha256);
    if (n < 0 || (size_t)n >= cap) return 0;
    return (size_t)n;
}

/* The boot-time transition: given the persisted state and whether the service
 * is a core one, decide what this boot must do.
 *
 *   trial    -> rolled_back   (previous trial boot crashed before committing;
 *                               restore /k1fs/warp/prev/<svc>)
 *   pending  -> trial         (this boot tries the staged update)
 *   anything -> unchanged     (idle/committed/rolled_back need no action) */
static enum wart_state wart_boot_transition(enum wart_state cur, int is_core) {
    (void)is_core;  /* all services roll back; core ones are called out in logs */
    if (cur == WART_TRIAL)   return WART_ROLLED_BACK;
    if (cur == WART_PENDING) return WART_TRIAL;
    return cur;
}

/* ---- svc-index.json parsing ---- */

struct wart_svc_entry {
    char image[64];
    char version[32];
    char sha256[65];
    uint64_t size;
    char url[256];
};

struct wart_index {
    uint64_t index_version;
    char expires[32];    /* RFC3339 UTC, e.g. "2030-01-01T00:00:00Z" */
    struct wart_svc_entry hello;
};

/* Copy the JSON string value for `key` (searched from `from`, bounded by
 * `len`) into `out`. Returns 1 on success. Same approach as warp.c json_str. */
static int wart_json_str(const char *from, size_t len, const char *key,
                         char *out, size_t cap) {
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

/* Extract an unsigned integer JSON value for `key`. Returns 1 on success. */
static int wart_json_u64(const char *from, size_t len, const char *key,
                         uint64_t *out) {
    size_t klen = strlen(key);
    if (len < klen) return 0;
    for (size_t i = 0; i + klen <= len; i++) {
        if (memcmp(from + i, key, klen) != 0) continue;
        size_t p = i + klen;
        while (p < len && (from[p] == ' ' || from[p] == ':')) p++;
        if (p >= len || from[p] < '0' || from[p] > '9') return 0;
        uint64_t v = 0;
        while (p < len && from[p] >= '0' && from[p] <= '9') {
            v = v * 10 + (uint64_t)(from[p] - '0');
            p++;
        }
        *out = v;
        return 1;
    }
    return 0;
}

/* Parse the svc-index.json document. Only the fields warp-init needs are
 * extracted; unknown fields are ignored. Returns 1 on success. */
static int wart_parse_index(const char *json, size_t len, struct wart_index *out) {
    memset(out, 0, sizeof *out);
    if (!wart_json_u64(json, len, "\"index_version\"", &out->index_version)) return 0;
    if (!wart_json_str(json, len, "\"expires\"", out->expires, sizeof out->expires)) return 0;

    /* Find the "hello" service entry within "services". */
    const char *svc = NULL;
    for (size_t i = 0; i + 10 <= len; i++)
        if (memcmp(json + i, "\"services\"", 10) == 0) { svc = json + i; break; }
    if (!svc) return 0;
    size_t rest = len - (size_t)(svc - json);

    const char *hello = NULL;
    for (size_t i = 0; i + 7 <= rest; i++)
        if (memcmp(svc + i, "\"hello\"", 7) == 0) { hello = svc + i; break; }
    if (!hello) return 0;
    rest = len - (size_t)(hello - json);

    if (!wart_json_str(hello, rest, "\"image\"", out->hello.image, sizeof out->hello.image)) return 0;
    if (!wart_json_str(hello, rest, "\"version\"", out->hello.version, sizeof out->hello.version)) return 0;
    if (!wart_json_str(hello, rest, "\"sha256\"", out->hello.sha256, sizeof out->hello.sha256)) return 0;
    if (!wart_json_str(hello, rest, "\"url\"", out->hello.url, sizeof out->hello.url)) return 0;
    if (!wart_json_u64(hello, rest, "\"size\"", &out->hello.size)) return 0;
    return 1;
}

/* ---- RFC3339 UTC timestamp ---- */

/* Days from civil epoch (Howard Hinnant's algorithm), proleptic Gregorian.
 * Returns days since 1970-01-01 for the date y-m-d. */
static int64_t wart_days_from_civil(int64_t y, unsigned m, unsigned d) {
    int64_t yy = (m <= 2) ? y - 1 : y;
    int64_t era = (yy >= 0 ? yy : yy - 399) / 400;
    unsigned yoe = (unsigned)(yy - era * 400);            /* [0, 399] */
    unsigned doy = (153 * (m > 2 ? m - 3 : m + 9) + 2) / 5 + d - 1;
    unsigned doey = yoe * 365 + yoe / 4 - yoe / 100 + doy; /* [0, 146096] */
    return era * 146097 + (int64_t)doey - 719468;
}

/* Parse "YYYY-MM-DDTHH:MM:SSZ" into seconds since the unix epoch.
 * Returns 1 on success, 0 on malformed input. */
static int wart_parse_rfc3339(const char *s, int64_t *out_epoch) {
    if (strlen(s) != 20) return 0;
    if (s[4] != '-' || s[7] != '-' || s[10] != 'T' ||
        s[13] != ':' || s[16] != ':' || s[19] != 'Z') return 0;
    int y = 0, mo = 0, d = 0, h = 0, mi = 0, sec = 0;
    for (int i = 0; i < 4; i++) { if (s[i] < '0' || s[i] > '9') return 0; y = y * 10 + (s[i] - '0'); }
    for (int i = 5; i < 7; i++) { if (s[i] < '0' || s[i] > '9') return 0; mo = mo * 10 + (s[i] - '0'); }
    for (int i = 8; i < 10; i++) { if (s[i] < '0' || s[i] > '9') return 0; d = d * 10 + (s[i] - '0'); }
    for (int i = 11; i < 13; i++) { if (s[i] < '0' || s[i] > '9') return 0; h = h * 10 + (s[i] - '0'); }
    for (int i = 14; i < 16; i++) { if (s[i] < '0' || s[i] > '9') return 0; mi = mi * 10 + (s[i] - '0'); }
    for (int i = 17; i < 19; i++) { if (s[i] < '0' || s[i] > '9') return 0; sec = sec * 10 + (s[i] - '0'); }
    if (mo < 1 || mo > 12 || d < 1 || d > 31 || h > 23 || mi > 59 || sec > 60) return 0;
    int64_t days = wart_days_from_civil(y, (unsigned)mo, (unsigned)d);
    *out_epoch = days * 86400 + h * 3600 + mi * 60 + sec;
    return 1;
}

/* ---- rollback protection (matches WARP 0.4.13 semantics) ---- */

/* Decide whether a remote index may replace the local one.
 *
 *   remote_version < local_version  -> reject (rollback attack)
 *   expires parsed and now > 2020-01-01 and now > expires -> reject (stale)
 *   otherwise                        -> accept
 *
 * `now_epoch` <= 0 means the RTC is unset/untrusted; the expiry check is
 * skipped then (an K1OS box without RTC must still boot). */
static int wart_check_rollback(uint64_t remote_version, const char *remote_expires,
                               uint64_t local_version, int64_t now_epoch) {
    if (remote_version < local_version) return 0;
    if (now_epoch > 1577836800LL) {  /* 2020-01-01T00:00:00Z */
        int64_t exp = 0;
        if (wart_parse_rfc3339(remote_expires, &exp) && now_epoch > exp) return 0;
    }
    return 1;
}

/* Case-insensitive hex digest comparison (both 64 chars). */
static int wart_hex_eq(const char *a, const char *b) {
    for (int i = 0; i < 64; i++) {
        char ca = a[i], cb = b[i];
        if (ca >= 'A' && ca <= 'F') ca = (char)(ca - 'A' + 'a');
        if (cb >= 'A' && cb <= 'F') cb = (char)(cb - 'A' + 'a');
        if (ca != cb) return 0;
    }
    return 1;
}

#endif /* WARPINIT_TRIAL_H */
