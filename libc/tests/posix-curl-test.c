/* Host unit test: the environment table and the HTTP/1.1 chunked decoder. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>
#include "k1k_chunked.h"

char *getenv(const char *name);
int setenv(const char *name, const char *value, int overwrite);
int unsetenv(const char *name);

static int bad;
#define CHECK(c, what) do { if (!(c)) { bad++; printf("FAIL %s\n", what); } } while (0)

struct buf { char data[512]; size_t len; };
static int sink(void *ctx, const unsigned char *d, size_t n) {
    struct buf *b = ctx;
    if (b->len + n >= sizeof b->data) return -1;
    memcpy(b->data + b->len, d, n);
    b->len += n;
    b->data[b->len] = 0;
    return 0;
}

static int decode(const char *in, size_t step, struct buf *out) {
    k1k_chunked c;
    k1k_chunked_init(&c);
    out->len = 0;
    out->data[0] = 0;
    size_t pos = 0, total = strlen(in);
    while (pos < total) {
        size_t n = total - pos < step ? total - pos : step;
        size_t consumed = 0;
        int r = k1k_chunked_push(&c, (const unsigned char *)in + pos, n, sink, out, &consumed);
        pos += consumed;
        if (r < 0) return -1;
        if (r == 1) return 0;
        if (consumed == 0) return -2;
    }
    return -3; /* body never terminated */
}

static void env_tests(void) {
    CHECK(getenv("OS") && strcmp(getenv("OS"), "K1OS") == 0, "default OS");
    CHECK(getenv("PATH") && strcmp(getenv("PATH"), "/SVC") == 0, "default PATH");
    CHECK(getenv("HOME") && strcmp(getenv("HOME"), "/k1fs") == 0, "default HOME");
    CHECK(getenv("NOPE") == NULL, "missing name");
    CHECK(setenv("A", "one", 1) == 0 && strcmp(getenv("A"), "one") == 0, "setenv");
    CHECK(setenv("A", "two", 0) == 0 && strcmp(getenv("A"), "one") == 0, "no overwrite");
    CHECK(setenv("A", "two", 1) == 0 && strcmp(getenv("A"), "two") == 0, "overwrite");
    CHECK(setenv("B", "bee", 1) == 0 && strcmp(getenv("B"), "bee") == 0, "second name");
    CHECK(unsetenv("A") == 0 && getenv("A") == NULL, "unsetenv");
    CHECK(strcmp(getenv("B"), "bee") == 0, "other name survives");
    CHECK(unsetenv("B") == 0 && getenv("B") == NULL, "unsetenv second");
    errno = 0;
    CHECK(setenv("BAD=NAME", "x", 1) == -1 && errno == EINVAL, "name with =");
    errno = 0;
    CHECK(setenv("", "x", 1) == -1 && errno == EINVAL, "empty name");
    errno = 0;
    CHECK(setenv(NULL, "x", 1) == -1 && errno == EINVAL, "null name");
    CHECK(getenv(NULL) == NULL && getenv("") == NULL, "bad getenv");
}

static void chunk_tests(void) {
    struct buf b;
    CHECK(decode("4\r\nK1K-\r\n8\r\nCHUNKED-\r\n3\r\nOK\n\r\n0\r\n\r\n", 4096, &b) == 0, "three chunks");
    CHECK(strcmp(b.data, "K1K-CHUNKED-OK\n") == 0, "three chunk body");
    CHECK(decode("4\r\nK1K-\r\n8\r\nCHUNKED-\r\n3\r\nOK\n\r\n0\r\n\r\n", 1, &b) == 0 &&
          strcmp(b.data, "K1K-CHUNKED-OK\n") == 0, "one byte at a time");
    CHECK(decode("5;name=value\r\nhello\r\n0\r\n\r\n", 3, &b) == 0 && strcmp(b.data, "hello") == 0,
          "chunk extension");
    CHECK(decode("a\r\n0123456789\r\n0\r\nX-Trailer: v\r\n\r\n", 7, &b) == 0 &&
          strcmp(b.data, "0123456789") == 0, "trailers");
    CHECK(decode("0\r\n\r\n", 4096, &b) == 0 && b.len == 0, "empty body");
    CHECK(decode("4\r\nK1K\r\n", 4096, &b) < 0, "unterminated body refused");
    CHECK(decode("zz\r\nK1K\r\n0\r\n\r\n", 4096, &b) == -1, "malformed size refused");
    CHECK(decode("2\r\nK1K0\r\n\r\n", 4096, &b) == -1, "missing chunk CRLF refused");
    CHECK(decode("\r\n0\r\n\r\n", 4096, &b) == -1, "empty size line refused");
    CHECK(decode("4\nK1K-\r\n0\r\n\r\n", 4096, &b) == -1, "bare LF refused");
}

int main(void) {
    env_tests();
    chunk_tests();
    printf("posix-curl-test: %s (%d failures)\n", bad ? "FAILED" : "ok", bad);
    return bad ? 1 : 0;
}
