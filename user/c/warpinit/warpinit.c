/* warpinit - offline /SVC integrity verification for K1K (Desk Card #42).
 *
 * tools/warp-disk.sh stages three extra files next to the service images:
 *   /SVC/SVC.IDX     "<IMAGE> <sha256-hex> <size-bytes>" lines, sorted by name
 *   /SVC/SVC.SIG     Ed25519 signature over the exact SVC.IDX bytes, base64
 *   /SVC/PUBKEY.HEX  hex Ed25519 public key of the throwaway build key
 *
 * This service verifies the detached signature, proves the check bites by
 * refusing a tampered copy of the index, then re-hashes every listed image
 * in 4 KiB chunks and compares size and digest. Mismatches are logged and
 * counted, never fatal: integrity failures must not block boot, and a
 * non-zero exit would make the supervisor restart this service forever.
 *
 * Crypto is Monocypher Ed25519 (linked from the WARP checkout, like
 * warpcheck) and BearSSL SHA-256. No custom crypto here. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <bearssl_hash.h>
#include "monocypher-ed25519.h"

#define IDX_CAP 32768   /* static: ~80 bytes per indexed service */
#define CHUNK   4096    /* streaming read buffer for the service images */

static char idx_text[IDX_CAP];
static size_t idx_len;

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

int main(void) {
    char pub_hex[128], sig_text[128];
    size_t pub_len, sig_len;
    uint8_t pub[32];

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
    return 0;
}
