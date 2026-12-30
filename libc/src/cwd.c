/* Working directory, access(), isatty() and the sleep family.
 *
 * The process working directory lives here: it starts at "/", chdir() proves
 * the target exists through the file service, and every relative path is
 * resolved against it by k1k_path_resolve(). Paths are normalized the same way
 * the shell normalizes its own ("." and ".." collapse, a trailing slash goes).
 */
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#include <errno.h>

#ifdef K1K_HOST_TEST
#include "../include/k1k.h"
#include "../include/time.h"
/* Declared here rather than through <unistd.h>: the host test compiles this
   file into one translation unit with the host's own headers. */
char *getcwd(char *buf, size_t size);
int chdir(const char *path);
int access(const char *path, int mode);
int isatty(int fd);
unsigned int sleep(unsigned int seconds);
int usleep(unsigned int usec);
#ifndef F_OK
#define F_OK 0
#define X_OK 1
#define W_OK 2
#define R_OK 4
#endif
#ifndef ENOTTY
#define ENOTTY 25
#endif
#else
#include <unistd.h>
#include <time.h>
#include <k1k.h>
#endif

#define K1K_PATH_MAX 256

static char g_cwd[K1K_PATH_MAX] = "/";

/* Join base and path, collapse "." and ".." and write the result to out;
   -1 when it does not fit. */
static int normalize(const char *base, const char *path, char *out, size_t cap) {
    char joined[2 * K1K_PATH_MAX];
    size_t n = 0;
    if (!out || cap < 2) return -1;
    if (path[0] != '/') {
        size_t bl = strlen(base);
        if (bl + 1 >= sizeof joined) return -1;
        memcpy(joined, base, bl);
        n = bl;
        if (n == 0 || joined[n - 1] != '/') joined[n++] = '/';
    }
    size_t pl = strlen(path);
    if (n + pl >= sizeof joined) return -1;
    memcpy(joined + n, path, pl);
    n += pl;
    joined[n] = '\0';

    size_t len = 0;
    out[0] = '\0';
    const char *p = joined;
    while (*p) {
        while (*p == '/') p++;
        if (!*p) break;
        const char *start = p;
        while (*p && *p != '/') p++;
        size_t clen = (size_t)(p - start);
        if (clen == 1 && start[0] == '.') continue;
        if (clen == 2 && start[0] == '.' && start[1] == '.') {
            while (len > 0 && out[len - 1] != '/') len--;
            if (len > 0) len--;
            out[len] = '\0';
            continue;
        }
        if (len + clen + 2 > cap) return -1;
        out[len++] = '/';
        memcpy(out + len, start, clen);
        len += clen;
        out[len] = '\0';
    }
    if (len == 0) {
        out[0] = '/';
        out[1] = '\0';
    }
    return 0;
}

int k1k_path_resolve(const char *path, char *out, size_t cap) {
    if (!path || !*path) return normalize(g_cwd, "", out, cap);
    return normalize(g_cwd, path, out, cap);
}

char *getcwd(char *buf, size_t size) {
    if (!buf || size == 0) { errno = EINVAL; return NULL; }
    size_t len = strlen(g_cwd);
    if (len + 1 > size) { errno = ERANGE; return NULL; }
    memcpy(buf, g_cwd, len + 1);
    return buf;
}

int chdir(const char *path) {
    char resolved[K1K_PATH_MAX];
    if (!path || k1k_path_resolve(path, resolved, sizeof resolved) != 0) {
        errno = EINVAL;
        return -1;
    }
    uint64_t size = 0;
    int is_dir = 0;
    if (k1kc_stat(resolved, strlen(resolved), &size, &is_dir) != 0) {
        errno = ENOENT;
        return -1;
    }
    if (!is_dir) { errno = ENOTDIR; return -1; }
    size_t len = strlen(resolved);
    if (len + 1 > sizeof g_cwd) { errno = ERANGE; return -1; }
    memcpy(g_cwd, resolved, len + 1);
    return 0;
}

int access(const char *path, int mode) {
    char resolved[K1K_PATH_MAX];
    (void)mode;   /* K1K has no permission bits: existence is all there is. */
    if (!path || k1k_path_resolve(path, resolved, sizeof resolved) != 0) {
        errno = EINVAL;
        return -1;
    }
    uint64_t size = 0;
    int is_dir = 0;
    if (k1kc_stat(resolved, strlen(resolved), &size, &is_dir) != 0) {
        errno = ENOENT;
        return -1;
    }
    return 0;
}

int isatty(int fd) {
    if (fd == 0 || fd == 1 || fd == 2) return 1;
    if (!k1k_fd_known(fd)) { errno = EBADF; return 0; }
    errno = ENOTTY;
    return 0;
}

int usleep(unsigned int usec) {
    k1kc_sleep_ms((uint64_t)usec / 1000u);
    return 0;
}

unsigned int sleep(unsigned int seconds) {
    k1kc_sleep_ms((uint64_t)seconds * 1000u);
    return 0;
}

int nanosleep(const struct timespec *req, struct timespec *rem) {
    if (!req || req->tv_sec < 0 || req->tv_nsec < 0 || req->tv_nsec >= 1000000000L) {
        errno = EINVAL;
        return -1;
    }
    uint64_t ms = (uint64_t)req->tv_sec * 1000u + (uint64_t)(req->tv_nsec / 1000000L);
    k1kc_sleep_ms(ms);
    if (rem) {
        rem->tv_sec = 0;
        rem->tv_nsec = 0;
    }
    return 0;
}
