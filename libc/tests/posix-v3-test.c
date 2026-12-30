/* Host unit test for the POSIX v3 layer: the working directory, access(),
 * isatty(), the sleep family, directory iteration and poll().
 *
 *   cc -O1 -Wall -Wextra -idirafter libc/include -o build/libc/posix-v3-test libc/tests/posix-v3-test.c
 */
#include <stdio.h>
#include <string.h>
#include <stdlib.h>
#include <stddef.h>
#include <stdint.h>
#include <errno.h>

#define K1K_HOST_TEST 1
#include "../src/cwd.c"
#include "../src/dirent.c"
#include "../src/poll.c"

static int failures;

static void check(int ok, const char *what) {
    printf("%s %s\n", ok ? "ok  " : "FAIL", what);
    if (!ok) failures++;
}

static const char *fake_dirs[] = { "/", "/SVC", "/k1fs", "/SVC/SUB" };
static const char *fake_files[] = { "/README.TXT", "/SVC/SH.ELF", "/SVC/MANIFEST.TXT",
                                    "/k1fs/README.k1fs" };

static int in_list(const char *const *list, size_t n, const char *path) {
    for (size_t i = 0; i < n; i++)
        if (strcmp(list[i], path) == 0) return 1;
    return 0;
}

static int fake_is_dir(const char *path) {
    return in_list(fake_dirs, sizeof fake_dirs / sizeof fake_dirs[0], path);
}

static int fake_exists(const char *path) {
    return fake_is_dir(path)
        || in_list(fake_files, sizeof fake_files / sizeof fake_files[0], path);
}

static void copy_path(const char *path, size_t path_len, char *out, size_t cap) {
    if (path_len + 1 > cap) path_len = cap - 1;
    memcpy(out, path, path_len);
    out[path_len] = '\0';
}

int k1kc_stat(const char *path, size_t path_len, uint64_t *out_size, int *out_is_dir) {
    char buf[256];
    copy_path(path, path_len, buf, sizeof buf);
    if (!fake_exists(buf)) return -3;
    if (out_size) *out_size = fake_is_dir(buf) ? 0 : 16;
    if (out_is_dir) *out_is_dir = fake_is_dir(buf);
    return 0;
}

long k1kc_list_dir(const char *path, size_t path_len, char *buf, size_t buf_cap) {
    char name[256];
    copy_path(path, path_len, name, sizeof name);
    if (!fake_is_dir(name)) return -3;

    const char *listing;
    if (strcmp(name, "/SVC") == 0) listing = "f:SH.ELF\nf:MANIFEST.TXT\nd:SUB\n";
    else if (strcmp(name, "/k1fs") == 0) listing = "f:README.k1fs\n";
    else if (strcmp(name, "/SVC/SUB") == 0) listing = "";
    else listing = "d:SVC\nf:README.TXT\n";

    size_t len = strlen(listing);
    if (len > buf_cap) len = buf_cap;
    memcpy(buf, listing, len);
    return (long)len;
}

static uint64_t slept_ms;

void k1kc_sleep_ms(uint64_t ms) { slept_ms += ms; }

int k1k_fd_known(int fd) { return fd >= 0 && fd < 4; }

int main(void) {
    char buf[64];

    check(getcwd(buf, sizeof buf) != NULL && strcmp(buf, "/") == 0, "getcwd starts at /");
    check(chdir("/SVC") == 0, "chdir /SVC");
    check(getcwd(buf, sizeof buf) != NULL && strcmp(buf, "/SVC") == 0, "getcwd is /SVC");
    check(chdir("..") == 0 && getcwd(buf, sizeof buf) && strcmp(buf, "/") == 0, "chdir ..");
    check(chdir("/SVC/") == 0 && getcwd(buf, sizeof buf) && strcmp(buf, "/SVC") == 0,
          "a trailing slash is dropped");
    check(chdir("/SVC/./SUB") == 0 && getcwd(buf, sizeof buf) && strcmp(buf, "/SVC/SUB") == 0,
          "a . component collapses");
    check(chdir("/k1fs") == 0 && getcwd(buf, sizeof buf) && strcmp(buf, "/k1fs") == 0,
          "the K1FS volume is a directory too");
    check(chdir("/NO_SUCH_DIR") == -1 && errno == ENOENT, "chdir to a missing directory fails");
    check(chdir("/README.TXT") == -1 && errno == ENOTDIR, "chdir to a file fails");
    check(chdir("/") == 0, "chdir back to /");
    check(getcwd(buf, 1) == NULL && errno == ERANGE, "getcwd into a short buffer fails");
    check(k1k_path_resolve("SVC/SH.ELF", buf, sizeof buf) == 0 && strcmp(buf, "/SVC/SH.ELF") == 0,
          "a relative path resolves against the cwd");

    check(access("/README.TXT", F_OK) == 0, "access on a file that exists");
    check(access("/SVC", F_OK) == 0, "access on a directory that exists");
    check(access("/NO_SUCH_FILE", F_OK) == -1 && errno == ENOENT, "access on a missing file");
    check(access("/README.TXT", R_OK | W_OK) == 0, "access with permission bits");

    check(isatty(0) == 1 && isatty(1) == 1 && isatty(2) == 1, "the terminal is a tty");
    check(isatty(3) == 0 && errno == ENOTTY, "an open file is not a tty");
    check(isatty(99) == 0 && errno == EBADF, "an invalid descriptor is EBADF");

    DIR *d = opendir("/SVC");
    check(d != NULL, "opendir /SVC");
    if (d) {
        int seen_sh = 0, seen_manifest = 0, seen_dir = 0, count = 0;
        struct dirent *e;
        while ((e = readdir(d)) != NULL) {
            count++;
            if (strcmp(e->d_name, "SH.ELF") == 0 && e->d_type == DT_REG) seen_sh = 1;
            if (strcmp(e->d_name, "MANIFEST.TXT") == 0 && e->d_type == DT_REG) seen_manifest = 1;
            if (strcmp(e->d_name, "SUB") == 0 && e->d_type == DT_DIR) seen_dir = 1;
        }
        check(count == 3, "readdir walked three entries");
        check(seen_sh && seen_manifest && seen_dir, "readdir reports names and types");
        rewinddir(d);
        check(readdir(d) != NULL, "rewinddir starts over");
        check(closedir(d) == 0, "closedir");
    }
    check(opendir("/README.TXT") == NULL && errno == ENOTDIR, "opendir on a file fails");
    check(opendir("/NO_SUCH_DIR") == NULL && errno == ENOENT, "opendir on a missing path fails");

    slept_ms = 0;
    check(usleep(1000) == 0 && slept_ms == 1, "usleep sleeps one millisecond");
    slept_ms = 0;
    check(sleep(2) == 0 && slept_ms == 2000, "sleep sleeps two seconds");
    struct timespec req = { 0, 5000000L }, rem = { 9, 9 };
    slept_ms = 0;
    check(nanosleep(&req, &rem) == 0 && slept_ms == 5, "nanosleep sleeps five milliseconds");
    check(rem.tv_sec == 0 && rem.tv_nsec == 0, "nanosleep reports nothing left");
    struct timespec bad = { 0, -1 };
    check(nanosleep(&bad, NULL) == -1 && errno == EINVAL, "nanosleep rejects a negative time");

    struct pollfd out = { 1, POLLOUT, 0 };
    check(poll(&out, 1, 0) == 1 && (out.revents & POLLOUT), "the terminal is writable");
    struct pollfd invalid = { 99, POLLIN, 0 };
    check(poll(&invalid, 1, 0) == 1 && (invalid.revents & POLLNVAL), "an invalid fd is POLLNVAL");
    struct pollfd quiet = { 0, POLLIN, 0 };
    check(poll(&quiet, 1, 0) == 0 && quiet.revents == 0, "nothing is ready with timeout 0");
    check(poll(NULL, 0, 0) == 0, "polling no descriptors returns 0");
    struct pollfd skipped = { -1, POLLIN, 0 };
    check(poll(&skipped, 1, 0) == 0 && skipped.revents == 0, "a negative fd is ignored");
    check(poll(NULL, 1, 0) == -1 && errno == EINVAL, "NULL with descriptors is EINVAL");

    if (failures) {
        printf("posix-v3-test: %d failure(s)\n", failures);
        return 1;
    }
    printf("posix-v3-test: all passed\n");
    return 0;
}
