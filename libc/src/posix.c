#include <fcntl.h>
#include <unistd.h>
#include <sys/stat.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>
#include <sys/socket.h>
#include <k1k.h>

/* POSIX descriptors over the file service. Descriptors 0/1/2 are the terminal:
   writes to 1 and 2 go to the console. A file opened for reading is loaded
   whole (the file service has no read-at-offset call), a file opened for
   writing is buffered and written once, at close. */

#define MAX_FD 32
#define WRITE_MAX (1u << 20)

struct fdentry {
    int used, writable, loaded;
    char *path;
    unsigned char *data;
    size_t len, cap, off;
};

static struct fdentry fds[MAX_FD];

static struct fdentry *slot(int fd) {
    if (fd < 3 || fd >= MAX_FD || !fds[fd].used) { errno = EBADF; return NULL; }
    return &fds[fd];
}

static void release(struct fdentry *f) {
    if (f->loaded) k1kc_unload(f->data, f->len);
    else free(f->data);
    free(f->path);
    memset(f, 0, sizeof *f);
}

static int grow(struct fdentry *f, size_t need) {
    if (need <= f->cap) return 0;
    if (need > WRITE_MAX) { errno = ENOSPC; return -1; }
    size_t cap = f->cap ? f->cap : 256;
    while (cap < need) cap *= 2;
    if (cap > WRITE_MAX) cap = WRITE_MAX;
    unsigned char *p = realloc(f->data, cap);
    if (!p) { errno = ENOMEM; return -1; }
    f->data = p;
    f->cap = cap;
    return 0;
}

int open(const char *path, int flags, ...) {
    if (!path || !*path) { errno = EINVAL; return -1; }
    int mode = 0;
    if (flags & O_CREAT) {
        va_list ap;
        va_start(ap, flags);
        mode = va_arg(ap, int);
        va_end(ap);
    }
    (void)mode;
    int fd = -1;
    for (int i = 3; i < MAX_FD; i++)
        if (!fds[i].used) { fd = i; break; }
    if (fd < 0) { errno = ENOMEM; return -1; }

    int want_write = (flags & O_WRONLY) || (flags & O_RDWR);
    struct fdentry *f = &fds[fd];
    memset(f, 0, sizeof *f);
    size_t plen = strlen(path);
    f->path = malloc(plen + 1);
    if (!f->path) { errno = ENOMEM; return -1; }
    memcpy(f->path, path, plen + 1);

    unsigned char *data = NULL;
    size_t len = 0;
    int have = k1kc_load(path, plen, &data, &len) == 0;
    if (!want_write) {
        if (!have) { free(f->path); errno = ENOENT; return -1; }
        f->data = data;
        f->len = len;
        f->loaded = 1;
    } else {
        if (have && !(flags & O_TRUNC)) {
            f->data = malloc(len ? len : 1);
            if (!f->data) { k1kc_unload(data, len); free(f->path); errno = ENOMEM; return -1; }
            memcpy(f->data, data, len);
            f->len = len;
            f->cap = len ? len : 1;
            k1kc_unload(data, len);
        } else if (have) {
            k1kc_unload(data, len);
        }
        f->writable = 1;
        f->off = (flags & O_APPEND) ? f->len : 0;
    }
    f->used = 1;
    return fd;
}

ssize_t read(int fd, void *buf, size_t n) {
    if (fd >= SOCK_FD_BASE) return (ssize_t)k1k_sock_read(fd, buf, n);
    if (fd == 0) return 0;
    struct fdentry *f = slot(fd);
    if (!f || f->writable) { errno = EBADF; return -1; }
    if (f->off >= f->len) return 0;
    size_t take = f->len - f->off;
    if (take > n) take = n;
    memcpy(buf, f->data + f->off, take);
    f->off += take;
    return (ssize_t)take;
}

ssize_t write(int fd, const void *buf, size_t n) {
    if (fd >= SOCK_FD_BASE) return (ssize_t)k1k_sock_write(fd, buf, n);
    if (fd == 1 || fd == 2) {
        long r = k1kc_write(fd, buf, n);
        return r < 0 ? -1 : (ssize_t)r;
    }
    struct fdentry *f = slot(fd);
    if (!f || !f->writable) { errno = EBADF; return -1; }
    if (n == 0) return 0;
    if (f->off > WRITE_MAX || n > WRITE_MAX - f->off) { errno = ENOSPC; return -1; }
    if (grow(f, f->off + n) != 0) return -1;
    memcpy(f->data + f->off, buf, n);
    f->off += n;
    if (f->off > f->len) f->len = f->off;
    return (ssize_t)n;
}

long lseek(int fd, long off, int whence) {
    struct fdentry *f = slot(fd);
    if (!f) return -1;
    long base = whence == SEEK_SET ? 0 : whence == SEEK_CUR ? (long)f->off : (long)f->len;
    if (whence != SEEK_SET && whence != SEEK_CUR && whence != SEEK_END) { errno = EINVAL; return -1; }
    long pos = base + off;
    if (pos < 0) { errno = EINVAL; return -1; }
    f->off = (size_t)pos;
    if (f->writable && f->off > f->len) f->len = f->off;
    return pos;
}

int close(int fd) {
    if (fd >= SOCK_FD_BASE) return k1k_sock_close(fd);
    if (fd == 0 || fd == 1 || fd == 2) return 0;
    struct fdentry *f = slot(fd);
    if (!f) return -1;
    int rc = 0;
    if (f->writable && k1kc_create(f->path, strlen(f->path), f->data, f->len, 1) != 0) {
        errno = EIO;
        rc = -1;
    }
    release(f);
    return rc;
}

pid_t getpid(void) {
    return (pid_t)k1kc_getpid();
}

int stat(const char *path, struct stat *st) {
    if (!path || !st) { errno = EINVAL; return -1; }
    uint64_t size = 0;
    int is_dir = 0;
    if (k1kc_stat(path, strlen(path), &size, &is_dir) != 0) { errno = ENOENT; return -1; }
    st->st_size = (unsigned long)size;
    st->st_mode = is_dir ? (S_IFDIR | 0755u) : (S_IFREG | 0644u);
    return 0;
}

int fstat(int fd, struct stat *st) {
    struct fdentry *f = slot(fd);
    if (!f) return -1;
    if (f->writable) {
        st->st_size = (unsigned long)f->len;
        st->st_mode = S_IFREG | 0644u;
        return 0;
    }
    return stat(f->path, st);
}

/* Whether fd names an open descriptor: the terminal, a file from open() or a
   socket. poll() and isatty() ask this instead of reaching into the table
   above or the socket table in socket.c. */
int k1k_fd_known(int fd) {
    if (fd < 0) return 0;
    if (fd < 3) return 1;
    if (fd >= SOCK_FD_BASE) {
#ifdef SOCK_MAX
        return fd < SOCK_FD_BASE + SOCK_MAX;
#else
        return 1;
#endif
    }
    return fd < MAX_FD && fds[fd].used;
}
