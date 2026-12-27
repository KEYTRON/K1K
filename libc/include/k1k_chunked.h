#ifndef K1K_CHUNKED_H
#define K1K_CHUNKED_H
#include <stddef.h>

/* Streaming decoder for HTTP/1.1 "Transfer-Encoding: chunked" bodies. It takes
   bytes as they arrive (in any fragmentation) and hands decoded data to a
   callback. Plain C, no K1K dependency, so the host unit tests use it too. */

typedef struct {
    int state;              /* 0 size line, 1 data, 2 data CRLF, 3 trailers, 4 done */
    unsigned long long remaining;
    int digits;             /* hex digits seen on the size line */
    int saw_cr;
    int line_len;           /* bytes on the current trailer line */
    int bad;
} k1k_chunked;

typedef int (*k1k_chunked_sink)(void *ctx, const unsigned char *data, size_t len);

void k1k_chunked_init(k1k_chunked *c);
/* Feed `len` bytes; `*consumed` says how many were taken (all of them unless
   the body ended). Returns 0 while the body is still open, 1 when the
   terminating zero-size chunk and its trailers are complete, -1 when the
   framing is malformed. */
int k1k_chunked_push(k1k_chunked *c, const unsigned char *in, size_t len,
                     k1k_chunked_sink sink, void *ctx, size_t *consumed);

#endif
