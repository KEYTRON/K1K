/* POSIX v5 realpath(): the canonical absolute form of a path.
 *
 * "." and ".." collapse, a run of slashes becomes one and a trailing slash
 * goes; a relative path is taken against the working directory.  The result
 * must name something that exists: stat() proves it, so a path through a
 * missing component fails instead of being handed back rewritten.
 *
 * Header-only dependencies (stdlib.h, string.h, errno.h, sys/stat.h,
 * unistd.h), so the host unit test in libc/tests/posix-v5-test.c compiles this
 * file directly.  The buffer must have room for K1K_REALPATH_MAX bytes; NULL
 * asks for a buffer of that size instead. */
#include <stdlib.h>
#include <string.h>
#include <errno.h>
#include <sys/stat.h>
#include <unistd.h>

#define K1K_REALPATH_MAX 1024

/* Join base and path, collapse "." and ".." and write the result to out;
   -1 when it does not fit.  ".." at the root is clamped, the way the shell and
   k1k_path_resolve() clamp it. */
static int realpath_canonical(const char *base, const char *path, char *out, size_t cap)
{
    char joined[2 * K1K_REALPATH_MAX];
    size_t n = 0, len = 0;
    const char *p;
    if (!out || cap < 2) return -1;
    if (path[0] != '/') {
        size_t bl = strlen(base);
        if (bl + 1 >= sizeof joined) return -1;
        memcpy(joined, base, bl);
        n = bl;
        if (n == 0 || joined[n - 1] != '/') joined[n++] = '/';
    }
    {
        size_t pl = strlen(path);
        if (n + pl >= sizeof joined) return -1;
        memcpy(joined + n, path, pl);
        n += pl;
        joined[n] = '\0';
    }

    out[0] = '\0';
    p = joined;
    while (*p) {
        const char *start;
        size_t clen;
        while (*p == '/') p++;
        if (!*p) break;
        start = p;
        while (*p && *p != '/') p++;
        clen = (size_t)(p - start);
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

char *realpath(const char *path, char *resolved)
{
    char canonical[K1K_REALPATH_MAX];
    char cwd[K1K_REALPATH_MAX];
    const char *base = "/";
    char *out = resolved;
    struct stat st;

    if (!path) {
        errno = EINVAL;
        return NULL;
    }
    if (!out) {
        out = malloc(K1K_REALPATH_MAX);
        if (!out) {
            errno = ENOMEM;
            return NULL;
        }
    }
    if (path[0] != '/') {
        if (!getcwd(cwd, sizeof cwd)) {
            if (out != resolved) free(out);
            return NULL;
        }
        base = cwd;
    }
    if (realpath_canonical(base, path, canonical, sizeof canonical) != 0) {
        if (out != resolved) free(out);
        errno = ERANGE;
        return NULL;
    }
    if (stat(canonical, &st) != 0) {
        if (out != resolved) free(out);
        return NULL;   /* stat() has already set errno */
    }
    memcpy(out, canonical, strlen(canonical) + 1);
    return out;
}
