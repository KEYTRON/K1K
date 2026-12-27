/* Host unit test for user/c/warp/inflate.h: the gzip/DEFLATE decoder and the
 * ustar walker the native K1K warp client depends on.
 *
 *   cc -O1 -Wall -Wextra -Iuser/c/warp libc/tests/warp-inflate-test.c -o /tmp/wit
 *   /tmp/wit <archive.tar.gz> "<expected files/hello.txt text>"
 *
 * It runs against a REAL gzip-compressed tar archive (tar -czf, and the
 * stored / fixed-Huffman variants), then proves the decoder fails closed on a
 * corrupted stream and that the tar walker refuses ".." and absolute paths. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "inflate.h"

static uint8_t gz[1 << 20];
static uint8_t tar[1 << 20];
static uint8_t scratch[1 << 20];

static int fail(const char *what) {
    printf("warp-inflate-test: FAIL: %s\n", what);
    return 1;
}

static void put_octal(uint8_t *dst, size_t value, int width) {
    for (int i = width - 2; i >= 0; i--) { dst[i] = (uint8_t)('0' + (value & 7)); value >>= 3; }
    dst[width - 1] = '\0';
}

/* Build a one-entry ustar header in memory. */
static void make_header(uint8_t *h, const char *name, size_t size) {
    memset(h, 0, 512);
    memcpy(h, name, strlen(name));
    memcpy(h + 100, "0000644\0", 8);
    memcpy(h + 108, "0000000\0", 8);
    memcpy(h + 116, "0000000\0", 8);
    put_octal(h + 124, size, 12);
    put_octal(h + 136, 0, 12);
    memcpy(h + 257, "ustar\0" "00", 8);
    uint32_t sum = 0;
    for (int i = 0; i < 512; i++) sum += (i >= 148 && i < 156) ? (uint32_t)' ' : h[i];
    put_octal(h + 148, sum, 8);
}

static int traversal_refused(const char *name) {
    uint8_t buf[1024];
    struct wtar_entry e;
    size_t off = 0;
    make_header(buf, name, 0);
    memset(buf + 512, 0, 512);
    return wtar_next(buf, sizeof buf, &off, &e) == -1;
}

int main(int argc, char **argv) {
    if (argc != 3) { printf("usage: warp-inflate-test <archive.tar.gz> <expected text>\n"); return 2; }

    FILE *f = fopen(argv[1], "rb");
    if (!f) return fail("cannot open archive");
    size_t gz_len = fread(gz, 1, sizeof gz, f);
    fclose(f);

    size_t tar_len = 0;
    int rc = wgz_gunzip(gz, gz_len, tar, sizeof tar, &tar_len);
    if (rc != 0) { printf("gunzip rc=%d\n", rc); return fail("gunzip of a real archive"); }

    int saw_manifest = 0, saw_hello = 0;
    size_t off = 0;
    struct wtar_entry e;
    for (;;) {
        int r = wtar_next(tar, tar_len, &off, &e);
        if (r < 0) return fail("tar walk");
        if (r == 0) break;
        if (strcmp(e.path, "manifest.json") == 0) saw_manifest = 1;
        if (strcmp(e.path, "files/hello.txt") == 0) {
            char want[256]; snprintf(want, sizeof want, "%s\n", argv[2]);
            if (e.size != strlen(want) || memcmp(e.data, want, e.size) != 0)
                return fail("files/hello.txt payload");
            saw_hello = 1;
        }
    }
    if (!saw_manifest) return fail("manifest.json missing");
    if (!saw_hello) return fail("files/hello.txt missing");

    /* Corrupted stream: the decoder must refuse, never return partial data. */
    size_t bad_len = 0;
    memcpy(scratch, gz, gz_len);
    scratch[gz_len / 2] ^= 0xff;
    if (wgz_gunzip(scratch, gz_len, tar, sizeof tar, &bad_len) == 0)
        return fail("corrupted stream accepted");

    /* Trailing CRC corruption alone must be caught by the trailer check. */
    memcpy(scratch, gz, gz_len);
    scratch[gz_len - 5] ^= 0x01;
    if (wgz_gunzip(scratch, gz_len, tar, sizeof tar, &bad_len) == 0)
        return fail("corrupted CRC accepted");

    if (!traversal_refused("../evil.txt")) return fail(".. traversal accepted");
    if (!traversal_refused("/etc/passwd")) return fail("absolute path accepted");
    if (!traversal_refused("files/../../evil")) return fail("embedded .. accepted");

    printf("warp-inflate-test: ok (%s, %zu bytes tar)\n", argv[1], tar_len);
    return 0;
}
