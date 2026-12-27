#include "k1k_chunked.h"

static int hexval(int c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

void k1k_chunked_init(k1k_chunked *c) {
    c->state = 0;
    c->remaining = 0;
    c->digits = 0;
    c->saw_cr = 0;
    c->line_len = 0;
    c->bad = 0;
}

int k1k_chunked_push(k1k_chunked *c, const unsigned char *in, size_t len,
                     k1k_chunked_sink sink, void *ctx, size_t *consumed) {
    size_t i = 0;
    for (; i < len; i++) {
        unsigned char b = in[i];
        if (c->state == 0) {           /* size line: hex [;ext] CRLF */
            if (c->saw_cr) {
                if (b != '\n') { c->bad = 1; break; }
                c->saw_cr = 0;
                if (!c->digits) { c->bad = 1; break; }
                c->digits = 0;
                c->line_len = 0;
                c->state = c->remaining ? 1 : 3;
                continue;
            }
            if (c->line_len) {              /* chunk extension: skip to CRLF */
                if (b == '\r') c->saw_cr = 1;
                else if (b == '\n') { c->bad = 1; break; }
                continue;
            }
            int d = hexval(b);
            if (d >= 0) {
                if (c->digits > 15 || c->line_len) { c->bad = 1; break; }
                c->remaining = c->remaining * 16 + (unsigned long long)d;
                c->digits++;
                continue;
            }
            if (b == ';' || b == ' ' || b == '\t') { c->line_len = 1; continue; }
            if (b == '\r' && c->digits) { c->saw_cr = 1; continue; }
            c->bad = 1;
            break;
        }
        if (c->state == 1) {           /* chunk data */
            size_t avail = len - i;
            size_t take = (unsigned long long)avail < c->remaining ? avail : (size_t)c->remaining;
            if (take && sink && sink(ctx, in + i, take) != 0) { c->bad = 1; break; }
            i += take - 1;
            c->remaining -= take;
            if (c->remaining == 0) c->state = 2;
            continue;
        }
        if (c->state == 2) {           /* the CRLF after chunk data */
            if (!c->saw_cr) {
                if (b != '\r') { c->bad = 1; break; }
                c->saw_cr = 1;
            } else {
                if (b != '\n') { c->bad = 1; break; }
                c->saw_cr = 0;
                c->state = 0;
            }
            continue;
        }
        if (c->state == 3) {           /* trailers, then the final CRLF */
            if (c->saw_cr) {
                if (b != '\n') { c->bad = 1; break; }
                c->saw_cr = 0;
                if (c->line_len == 0) { c->state = 4; i++; break; }
                c->line_len = 0;
                continue;
            }
            if (b == '\r') { c->saw_cr = 1; continue; }
            c->line_len++;
            continue;
        }
        break;                          /* done */
    }
    if (consumed) *consumed = i;
    if (c->bad) return -1;
    return c->state == 4 ? 1 : 0;
}
