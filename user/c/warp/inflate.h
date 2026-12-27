/* inflate.h - freestanding RFC 1952 gzip + RFC 1951 DEFLATE + POSIX ustar
 * reader used by the native K1K `warp` package client.
 *
 * Header-only and dependency free (stdint/stddef/string only) so the same
 * code is compiled into the ring-3 client and into the host unit test
 * (libc/tests/warp-inflate-test.c). No dynamic memory: every routine works on
 * caller-provided buffers and refuses to write past the end.
 *
 * All decoders fail closed: a truncated stream, a bad CRC32/ISIZE trailer, a
 * malformed Huffman table or an out-of-range back-reference returns a
 * negative code instead of a partially trusted result. */
#ifndef WARP_INFLATE_H
#define WARP_INFLATE_H

#include <stddef.h>
#include <stdint.h>
#include <string.h>

/* ------------------------------------------------------------------ CRC32 */

static uint32_t wgz_crc32(const uint8_t *data, size_t len) {
    uint32_t crc = 0xffffffffu;
    for (size_t i = 0; i < len; i++) {
        crc ^= data[i];
        for (int b = 0; b < 8; b++)
            crc = (crc >> 1) ^ (0xedb88320u & (uint32_t)(-(int32_t)(crc & 1u)));
    }
    return ~crc;
}

/* --------------------------------------------------------------- bitreader */

struct wgz_bits {
    const uint8_t *in;
    size_t len;
    size_t pos;
    uint32_t buf;
    int cnt;
    int err;
};

static uint32_t wgz_bits(struct wgz_bits *b, int need) {
    while (b->cnt < need) {
        if (b->pos >= b->len) { b->err = 1; return 0; }
        b->buf |= (uint32_t)b->in[b->pos++] << b->cnt;
        b->cnt += 8;
    }
    uint32_t v = b->buf & ((need == 32) ? 0xffffffffu : ((1u << need) - 1u));
    b->buf >>= need;
    b->cnt -= need;
    return v;
}

/* --------------------------------------------------------------- huffman */

struct wgz_huff {
    uint16_t count[16];
    uint16_t symbol[288];
};

static int wgz_huff_build(struct wgz_huff *h, const uint8_t *lengths, int n) {
    uint16_t offs[16];
    for (int i = 0; i < 16; i++) h->count[i] = 0;
    for (int i = 0; i < n; i++) h->count[lengths[i]]++;
    h->count[0] = 0;
    offs[0] = 0; offs[1] = 0;
    for (int len = 1; len < 15; len++) offs[len + 1] = (uint16_t)(offs[len] + h->count[len]);
    for (int i = 0; i < n; i++)
        if (lengths[i]) h->symbol[offs[lengths[i]]++] = (uint16_t)i;
    return 0;
}

static int wgz_decode(struct wgz_bits *b, const struct wgz_huff *h) {
    int code = 0, first = 0, index = 0;
    for (int len = 1; len <= 15; len++) {
        code |= (int)wgz_bits(b, 1);
        if (b->err) return -1;
        int count = h->count[len];
        if (code - count < first) return h->symbol[index + (code - first)];
        index += count;
        first += count;
        first <<= 1;
        code <<= 1;
    }
    return -1;
}

static const uint16_t wgz_len_base[29] = {
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31,
    35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258};
static const uint8_t wgz_len_extra[29] = {
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2,
    3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0};
static const uint16_t wgz_dist_base[30] = {
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193,
    257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577};
static const uint8_t wgz_dist_extra[30] = {
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6,
    7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13};

static int wgz_block(struct wgz_bits *b, const struct wgz_huff *lc, const struct wgz_huff *dc,
                     uint8_t *out, size_t cap, size_t *out_len) {
    for (;;) {
        int sym = wgz_decode(b, lc);
        if (sym < 0) return -1;
        if (sym < 256) {
            if (*out_len >= cap) return -1;
            out[(*out_len)++] = (uint8_t)sym;
        } else if (sym == 256) {
            return 0;
        } else {
            sym -= 257;
            if (sym >= 29) return -1;
            uint32_t len = wgz_len_base[sym] + wgz_bits(b, wgz_len_extra[sym]);
            int dsym = wgz_decode(b, dc);
            if (dsym < 0 || dsym >= 30) return -1;
            uint32_t dist = wgz_dist_base[dsym] + wgz_bits(b, wgz_dist_extra[dsym]);
            if (b->err || dist > *out_len || (size_t)len > cap - *out_len) return -1;
            size_t from = *out_len - dist;
            for (uint32_t i = 0; i < len; i++) out[(*out_len)++] = out[from + i];
        }
    }
}

static void wgz_fixed(struct wgz_huff *lc, struct wgz_huff *dc) {
    uint8_t lengths[288];
    for (int i = 0; i < 144; i++) lengths[i] = 8;
    for (int i = 144; i < 256; i++) lengths[i] = 9;
    for (int i = 256; i < 280; i++) lengths[i] = 7;
    for (int i = 280; i < 288; i++) lengths[i] = 8;
    wgz_huff_build(lc, lengths, 288);
    for (int i = 0; i < 30; i++) lengths[i] = 5;
    wgz_huff_build(dc, lengths, 30);
}

static int wgz_dynamic(struct wgz_bits *b, struct wgz_huff *lc, struct wgz_huff *dc) {
    static const uint8_t order[19] = {16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15};
    uint8_t lengths[288 + 30];
    int hlit = (int)wgz_bits(b, 5) + 257;
    int hdist = (int)wgz_bits(b, 5) + 1;
    int hclen = (int)wgz_bits(b, 4) + 4;
    if (b->err || hlit > 286 || hdist > 30) return -1;
    uint8_t clen[19];
    memset(clen, 0, sizeof clen);
    for (int i = 0; i < hclen; i++) clen[order[i]] = (uint8_t)wgz_bits(b, 3);
    if (b->err) return -1;
    struct wgz_huff cl;
    wgz_huff_build(&cl, clen, 19);
    int n = 0;
    while (n < hlit + hdist) {
        int sym = wgz_decode(b, &cl);
        if (sym < 0) return -1;
        if (sym < 16) {
            lengths[n++] = (uint8_t)sym;
        } else {
            int rep;
            uint8_t val = 0;
            if (sym == 16) {
                if (n == 0) return -1;
                val = lengths[n - 1];
                rep = 3 + (int)wgz_bits(b, 2);
            } else if (sym == 17) {
                rep = 3 + (int)wgz_bits(b, 3);
            } else {
                rep = 11 + (int)wgz_bits(b, 7);
            }
            if (b->err || n + rep > hlit + hdist) return -1;
            while (rep--) lengths[n++] = val;
        }
    }
    if (lengths[256] == 0) return -1;   /* no end-of-block code: malformed */
    wgz_huff_build(lc, lengths, hlit);
    wgz_huff_build(dc, lengths + hlit, hdist);
    return 0;
}

/* Raw RFC 1951 stream -> out. Returns 0 on success, -1 on any malformed or
 * truncated input, -2 when the output buffer is too small. */
static int wgz_inflate(const uint8_t *in, size_t in_len, uint8_t *out, size_t cap, size_t *out_len) {
    struct wgz_bits b;
    b.in = in; b.len = in_len; b.pos = 0; b.buf = 0; b.cnt = 0; b.err = 0;
    *out_len = 0;
    int last = 0;
    while (!last) {
        last = (int)wgz_bits(&b, 1);
        int type = (int)wgz_bits(&b, 2);
        if (b.err) return -1;
        if (type == 0) {
            b.buf = 0; b.cnt = 0;                     /* align to a byte */
            if (b.pos + 4 > b.len) return -1;
            unsigned len = (unsigned)in[b.pos] | ((unsigned)in[b.pos + 1] << 8);
            unsigned nlen = (unsigned)in[b.pos + 2] | ((unsigned)in[b.pos + 3] << 8);
            b.pos += 4;
            if ((len ^ 0xffffu) != nlen) return -1;
            if (b.pos + len > b.len || len > cap - *out_len) return -1;
            memcpy(out + *out_len, in + b.pos, len);
            *out_len += len;
            b.pos += len;
        } else if (type == 1 || type == 2) {
            struct wgz_huff lc, dc;
            if (type == 1) wgz_fixed(&lc, &dc);
            else if (wgz_dynamic(&b, &lc, &dc) != 0) return -1;
            if (wgz_block(&b, &lc, &dc, out, cap, out_len) != 0)
                return (*out_len >= cap) ? -2 : -1;
        } else {
            return -1;
        }
    }
    return b.err ? -1 : 0;
}

/* RFC 1952 gzip container around wgz_inflate, with CRC32 and ISIZE checks. */
static int wgz_gunzip(const uint8_t *in, size_t in_len, uint8_t *out, size_t cap, size_t *out_len) {
    if (in_len < 18) return -1;
    if (in[0] != 0x1f || in[1] != 0x8b || in[2] != 8) return -1;
    uint8_t flg = in[3];
    size_t p = 10;
    if (flg & 0x04) {                              /* FEXTRA */
        if (p + 2 > in_len) return -1;
        size_t xlen = (size_t)in[p] | ((size_t)in[p + 1] << 8);
        p += 2 + xlen;
    }
    if (flg & 0x08) { while (p < in_len && in[p]) p++; p++; }   /* FNAME */
    if (flg & 0x10) { while (p < in_len && in[p]) p++; p++; }   /* FCOMMENT */
    if (flg & 0x02) p += 2;                        /* FHCRC */
    if (p + 8 > in_len) return -1;
    int rc = wgz_inflate(in + p, in_len - p - 8, out, cap, out_len);
    if (rc != 0) return rc;
    const uint8_t *t = in + in_len - 8;
    uint32_t crc = (uint32_t)t[0] | ((uint32_t)t[1] << 8) | ((uint32_t)t[2] << 16) | ((uint32_t)t[3] << 24);
    uint32_t isize = (uint32_t)t[4] | ((uint32_t)t[5] << 8) | ((uint32_t)t[6] << 16) | ((uint32_t)t[7] << 24);
    if (crc != wgz_crc32(out, *out_len)) return -3;      /* CRC mismatch */
    if (isize != (uint32_t)(*out_len & 0xffffffffu)) return -4; /* ISIZE mismatch */
    return 0;
}

/* ------------------------------------------------------------------ ustar */

struct wtar_entry {
    char path[128];
    int is_dir;
    const uint8_t *data;
    size_t size;
};

/* Reject absolute paths and any ".." component: a package must never be able
 * to write outside the directory it is extracted into. */
static int wtar_path_safe(const char *name) {
    if (!name[0] || name[0] == '/') return 0;
    const char *p = name;
    while (*p) {
        if (p[0] == '.' && p[1] == '.' && (p[2] == '/' || p[2] == '\0')) return 0;
        while (*p && *p != '/') p++;
        if (*p == '/') p++;
    }
    return 1;
}

/* Walk one ustar header at *off. Returns 1 when an entry was produced, 0 at
 * the end of the archive, -1 on a malformed/unsafe header. */
static int wtar_next(const uint8_t *tar, size_t len, size_t *off, struct wtar_entry *e) {
    size_t p = *off;
    while (p + 512 <= len) {
        const uint8_t *h = tar + p;
        if (h[0] == 0) { p += 512; continue; }          /* zero block: end/ padding */
        if (memcmp(h + 257, "ustar", 5) != 0) return -1;
        size_t size = 0;
        for (int i = 0; i < 12; i++) {
            if (h[124 + i] == 0 || h[124 + i] == ' ') break;
            if (h[124 + i] < '0' || h[124 + i] > '7') return -1;
            size = size * 8 + (size_t)(h[124 + i] - '0');
        }
        memcpy(e->path, h, 100);
        e->path[100] = '\0';
        if (memcmp(h + 345, "ustar", 5) == 0 && h[345]) {   /* ustar prefix */
            char prefix[156];
            memcpy(prefix, h + 345, 155);
            prefix[155] = '\0';
            if (prefix[0]) {
                char joined[128];
                size_t n = 0;
                for (size_t i = 0; prefix[i] && n < sizeof joined - 2; i++) joined[n++] = prefix[i];
                joined[n++] = '/';
                for (size_t i = 0; e->path[i] && n < sizeof joined - 1; i++) joined[n++] = e->path[i];
                joined[n] = '\0';
                memcpy(e->path, joined, n + 1);
            }
        }
        if (!wtar_path_safe(e->path)) return -1;
        e->is_dir = (h[156] == '5');
        e->size = e->is_dir ? 0 : size;
        if (p + 512 + size > len) return -1;
        e->data = tar + p + 512;
        *off = p + 512 + ((size + 511) & ~(size_t)511);
        return 1;
    }
    return 0;
}

#endif /* WARP_INFLATE_H */
