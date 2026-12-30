/* POSIX sockets over the `net` service (netproto), see user/libc-sys.
 *
 * The pure helpers (byte order, dotted quads) carry no K1K dependency, so the
 * host unit test in libc/tests compiles this file with K1K_HOST_TEST and
 * includes the K1K headers by path instead of through <> (which would find
 * the host's own <sys/socket.h> first). */
#ifdef K1K_HOST_TEST
/* Keep the host's own socket headers out of this file: the K1K ones below
   define the same names. */
#define _SYS_SOCKET_H 1
#define _BITS_SOCKET_H 1
#define _NETINET_IN_H 1
#define _ARPA_INET_H 1
#include "../include/sys/socket.h"
#include "../include/netinet/in.h"
#include "../include/arpa/inet.h"
#else
#include <sys/socket.h>
#include <netinet/in.h>
#include <arpa/inet.h>
#include <k1k.h>
#endif
#include <string.h>
#include <stddef.h>
#include <errno.h>

/* x86-64 is little-endian, and the two directions are the same swap. */
uint16_t htons(uint16_t v) { return (uint16_t)((v << 8) | (v >> 8)); }
uint16_t ntohs(uint16_t v) { return htons(v); }
uint32_t htonl(uint32_t v) {
    return ((v & 0x000000FFu) << 24) | ((v & 0x0000FF00u) << 8)
         | ((v & 0x00FF0000u) >> 8) | ((v & 0xFF000000u) >> 24);
}
uint32_t ntohl(uint32_t v) { return htonl(v); }

/* Strict dotted quad: four decimal parts, no leading sign, no trailing
   text, each at most 255. */
int inet_pton(int af, const char *s, void *dst) {
    if (af != AF_INET) { errno = EAFNOSUPPORT; return -1; }
    if (!s || !dst) return 0;
    unsigned char b[4];
    for (int part = 0; part < 4; part++) {
        if (*s < '0' || *s > '9') return 0;
        unsigned v = 0;
        int digits = 0;
        while (*s >= '0' && *s <= '9') {
            v = v * 10u + (unsigned)(*s - '0');
            s++;
            if (++digits > 3 || v > 255u) return 0;
        }
        b[part] = (unsigned char)v;
        if (part < 3) {
            if (*s != '.') return 0;
            s++;
        }
    }
    if (*s != '\0') return 0;
    memcpy(dst, b, 4);
    return 1;
}

char *inet_ntop(int af, const void *src, char *dst, socklen_t size) {
    if (af != AF_INET) { errno = EAFNOSUPPORT; return NULL; }
    if (!src || !dst) { errno = EINVAL; return NULL; }
    const unsigned char *b = src;
    char tmp[16];
    char *p = tmp;
    for (int i = 0; i < 4; i++) {
        unsigned v = b[i];
        if (v >= 100u) { *p++ = (char)('0' + v / 100u); v %= 100u; }
        if (v >= 10u) { *p++ = (char)('0' + v / 10u); v %= 10u; }
        *p++ = (char)('0' + v);
        if (i < 3) *p++ = '.';
    }
    *p = '\0';
    size_t len = (size_t)(p - tmp);
    if (len + 1 > (size_t)size) { errno = ENOSPC; return NULL; }
    memcpy(dst, tmp, len + 1);
    return dst;
}

uint32_t inet_addr(const char *s) {
    uint32_t a = 0;
    if (!s || inet_pton(AF_INET, s, &a) != 1) return INADDR_NONE;
    return a;
}

#ifndef K1K_HOST_TEST

struct sock {
    int used, dgram, bound, listening, connected;
    int handle;      /* netproto id; -1 until connect/bind/listen */
    uint16_t port;   /* host order */
    uint32_t peer;   /* ip_be of a connected datagram socket */
    uint16_t peer_port;
};

static struct sock socks[SOCK_MAX];

static struct sock *sock_slot(int fd) {
    if (fd < SOCK_FD_BASE || fd >= SOCK_FD_BASE + SOCK_MAX) { errno = ENOTSOCK; return NULL; }
    struct sock *s = &socks[fd - SOCK_FD_BASE];
    if (!s->used) { errno = ENOTSOCK; return NULL; }
    return s;
}

static int sock_alloc(void) {
    for (int i = 0; i < SOCK_MAX; i++) {
        if (!socks[i].used) {
            memset(&socks[i], 0, sizeof socks[i]);
            socks[i].used = 1;
            socks[i].handle = -1;
            return SOCK_FD_BASE + i;
        }
    }
    errno = EMFILE;
    return -1;
}

static int addr_in(const struct sockaddr *addr, socklen_t len, struct sockaddr_in *out) {
    if (!addr || len < (socklen_t)sizeof *out) { errno = EINVAL; return -1; }
    if (addr->sa_family != AF_INET) { errno = EAFNOSUPPORT; return -1; }
    memcpy(out, addr, sizeof *out);
    return 0;
}

int socket(int domain, int type, int protocol) {
    if (domain != AF_INET) { errno = EAFNOSUPPORT; return -1; }
    int dgram;
    if (type == SOCK_STREAM) dgram = 0;
    else if (type == SOCK_DGRAM) dgram = 1;
    else { errno = EPROTONOSUPPORT; return -1; }
    if (protocol != 0 && protocol != (dgram ? IPPROTO_UDP : IPPROTO_TCP)) {
        errno = EPROTONOSUPPORT;
        return -1;
    }
    int fd = sock_alloc();
    if (fd < 0) return -1;
    socks[fd - SOCK_FD_BASE].dgram = dgram;
    return fd;
}

int bind(int fd, const struct sockaddr *addr, socklen_t len) {
    struct sock *s = sock_slot(fd);
    if (!s) return -1;
    struct sockaddr_in sa;
    if (addr_in(addr, len, &sa) != 0) return -1;
    if (s->bound) { errno = EADDRINUSE; return -1; }
    uint16_t port = ntohs(sa.sin_port);
    if (s->dgram) {
        int h = k1kc_sock_udp_bind(port);
        if (h < 0) { errno = EADDRINUSE; return -1; }
        s->handle = h;
    }
    s->port = port;
    s->bound = 1;
    return 0;
}

int listen(int fd, int backlog) {
    (void)backlog;
    struct sock *s = sock_slot(fd);
    if (!s) return -1;
    if (s->dgram) { errno = EOPNOTSUPP; return -1; }
    if (s->listening) { errno = EISCONN; return -1; }
    int h = k1kc_sock_tcp_listen(s->port);
    if (h < 0) { errno = EADDRINUSE; return -1; }
    s->handle = h;
    s->listening = 1;
    return 0;
}

int accept(int fd, struct sockaddr *addr, socklen_t *len) {
    struct sock *s = sock_slot(fd);
    if (!s) return -1;
    if (s->dgram || !s->listening) { errno = EINVAL; return -1; }
    uint32_t ip_be = 0;
    uint16_t port = 0;
    int h = k1kc_sock_tcp_accept(s->handle, &ip_be, &port);
    if (h < 0) { errno = h == -2 ? EAGAIN : ECONNABORTED; return -1; }
    int nfd = sock_alloc();
    if (nfd < 0) {
        k1kc_sock_tcp_close(h);
        return -1;
    }
    struct sock *n = &socks[nfd - SOCK_FD_BASE];
    n->handle = h;
    n->bound = 1;
    n->connected = 1;
    if (addr && len && *len >= (socklen_t)sizeof(struct sockaddr_in)) {
        struct sockaddr_in sa;
        memset(&sa, 0, sizeof sa);
        sa.sin_family = AF_INET;
        sa.sin_port = htons(port);
        sa.sin_addr.s_addr = htonl(ip_be);
        memcpy(addr, &sa, sizeof sa);
        *len = (socklen_t)sizeof sa;
    } else if (len) {
        *len = 0;
    }
    return nfd;
}

int connect(int fd, const struct sockaddr *addr, socklen_t len) {
    struct sock *s = sock_slot(fd);
    if (!s) return -1;
    struct sockaddr_in sa;
    if (addr_in(addr, len, &sa) != 0) return -1;
    if (s->dgram) {
        if (s->handle < 0) {
            int h = k1kc_sock_udp_bind(0);
            if (h < 0) { errno = EADDRINUSE; return -1; }
            s->handle = h;
        }
        s->peer = ntohl(sa.sin_addr.s_addr);
        s->peer_port = ntohs(sa.sin_port);
        s->connected = 1;
        return 0;
    }
    if (s->connected) { errno = EISCONN; return -1; }
    int h = k1kc_sock_tcp_connect(ntohl(sa.sin_addr.s_addr), ntohs(sa.sin_port));
    if (h < 0) { errno = h == -2 ? ETIMEDOUT : ECONNREFUSED; return -1; }
    s->handle = h;
    s->connected = 1;
    return 0;
}

k1k_ssize_t send(int fd, const void *buf, size_t n, int flags) {
    (void)flags;
    struct sock *s = sock_slot(fd);
    if (!s) return -1;
    if (!s->connected) { errno = ENOTCONN; return -1; }
    long r = s->dgram
        ? k1kc_sock_udp_sendto(s->handle, s->peer, s->peer_port, buf, n)
        : k1kc_sock_tcp_send(s->handle, buf, n);
    if (r < 0) { errno = EIO; return -1; }
    return (k1k_ssize_t)r;
}

k1k_ssize_t recv(int fd, void *buf, size_t n, int flags) {
    (void)flags;
    struct sock *s = sock_slot(fd);
    if (!s) return -1;
    if (!s->connected) { errno = ENOTCONN; return -1; }
    uint32_t ip_be = 0;
    uint16_t port = 0;
    long r = s->dgram
        ? k1kc_sock_udp_recvfrom(s->handle, buf, n, &ip_be, &port)
        : k1kc_sock_tcp_recv(s->handle, buf, n);
    if (r == -2) { errno = EAGAIN; return -1; }
    if (r < 0) { errno = EIO; return -1; }
    return (k1k_ssize_t)r;
}

k1k_ssize_t sendto(int fd, const void *buf, size_t n, int flags,
               const struct sockaddr *addr, socklen_t len) {
    struct sock *s = sock_slot(fd);
    if (!s) return -1;
    if (!s->dgram) return send(fd, buf, n, flags);
    struct sockaddr_in sa;
    if (addr_in(addr, len, &sa) != 0) return -1;
    if (s->handle < 0) {
        int h = k1kc_sock_udp_bind(0);
        if (h < 0) { errno = EADDRINUSE; return -1; }
        s->handle = h;
    }
    long r = k1kc_sock_udp_sendto(s->handle, ntohl(sa.sin_addr.s_addr), ntohs(sa.sin_port), buf, n);
    if (r < 0) { errno = EIO; return -1; }
    return (k1k_ssize_t)r;
}

k1k_ssize_t recvfrom(int fd, void *buf, size_t n, int flags,
                 struct sockaddr *addr, socklen_t *len) {
    struct sock *s = sock_slot(fd);
    if (!s) return -1;
    if (!s->dgram) return recv(fd, buf, n, flags);
    uint32_t ip_be = 0;
    uint16_t port = 0;
    long r = k1kc_sock_udp_recvfrom(s->handle, buf, n, &ip_be, &port);
    if (r == -2) { errno = EAGAIN; return -1; }
    if (r < 0) { errno = EIO; return -1; }
    if (addr && len && *len >= (socklen_t)sizeof(struct sockaddr_in)) {
        struct sockaddr_in sa;
        memset(&sa, 0, sizeof sa);
        sa.sin_family = AF_INET;
        sa.sin_port = htons(port);
        sa.sin_addr.s_addr = htonl(ip_be);
        memcpy(addr, &sa, sizeof sa);
        *len = (socklen_t)sizeof sa;
    } else if (len) {
        *len = 0;
    }
    return (k1k_ssize_t)r;
}

k1k_ssize_t k1k_sock_read(int fd, void *buf, size_t n) { return recv(fd, buf, n, 0); }
k1k_ssize_t k1k_sock_write(int fd, const void *buf, size_t n) { return send(fd, buf, n, 0); }

int k1k_sock_close(int fd) {
    struct sock *s = sock_slot(fd);
    if (!s) return -1;
    int rc = 0;
    if (s->handle >= 0) {
        int r = s->dgram ? k1kc_sock_udp_close(s->handle) : k1kc_sock_tcp_close(s->handle);
        if (r < 0) { errno = EIO; rc = -1; }
    }
    memset(s, 0, sizeof *s);
    return rc;
}

#endif
