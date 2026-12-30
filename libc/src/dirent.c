/* Directory iteration over the file service.
 *
 * k1kc_list_dir() hands back the whole listing as "<type>:<name>\n" lines, so
 * one call fills a buffer and readdir() walks it; the file service has no
 * cursor to keep between calls.
 */
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>

#ifdef K1K_HOST_TEST
#include "../include/k1k.h"
#include "../include/dirent.h"
#else
#include <unistd.h>
#include <dirent.h>
#include <k1k.h>
#endif

#define DIR_BUF_CAP 8192

struct k1k_dir {
    char *buf;
    size_t len;
    size_t off;
    struct dirent ent;
};

DIR *opendir(const char *name) {
    char path[256];
    if (!name || k1k_path_resolve(name, path, sizeof path) != 0) {
        errno = EINVAL;
        return NULL;
    }
    uint64_t size = 0;
    int is_dir = 0;
    if (k1kc_stat(path, strlen(path), &size, &is_dir) != 0) {
        errno = ENOENT;
        return NULL;
    }
    if (!is_dir) { errno = ENOTDIR; return NULL; }

    char *buf = malloc(DIR_BUF_CAP);
    if (!buf) { errno = ENOMEM; return NULL; }
    long n = k1kc_list_dir(path, strlen(path), buf, DIR_BUF_CAP);
    if (n < 0) {
        free(buf);
        errno = (n == -1) ? EACCES : ENOENT;
        return NULL;
    }
    DIR *d = malloc(sizeof *d);
    if (!d) { free(buf); errno = ENOMEM; return NULL; }
    d->buf = buf;
    d->len = (size_t)n;
    d->off = 0;
    memset(&d->ent, 0, sizeof d->ent);
    return d;
}

struct dirent *readdir(DIR *dirp) {
    if (!dirp || !dirp->buf) { errno = EBADF; return NULL; }
    while (dirp->off < dirp->len) {
        char *line = dirp->buf + dirp->off;
        char *nl = memchr(line, '\n', dirp->len - dirp->off);
        size_t line_len = nl ? (size_t)(nl - line) : (dirp->len - dirp->off);
        dirp->off += line_len + (nl ? 1 : 0);
        if (line_len < 3 || line[1] != ':') continue;   /* not an entry line */

        size_t name_len = line_len - 2;
        if (name_len > NAME_MAX) name_len = NAME_MAX;
        memset(&dirp->ent, 0, sizeof dirp->ent);
        dirp->ent.d_type = (unsigned char)(line[0] == 'd' ? DT_DIR
                                      : line[0] == 'f' ? DT_REG : DT_UNKNOWN);
        memcpy(dirp->ent.d_name, line + 2, name_len);
        dirp->ent.d_name[name_len] = '\0';
        return &dirp->ent;
    }
    return NULL;   /* end of directory: errno is left alone, as POSIX wants */
}

void rewinddir(DIR *dirp) {
    if (dirp) dirp->off = 0;
}

int closedir(DIR *dirp) {
    if (!dirp) { errno = EBADF; return -1; }
    free(dirp->buf);
    free(dirp);
    return 0;
}
