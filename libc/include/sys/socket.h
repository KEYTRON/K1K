#ifndef _K1K_SYS_SOCKET_H
#define _K1K_SYS_SOCKET_H
#include <stddef.h>
#include <stdint.h>

/* POSIX sockets over the net service. Descriptors start at SOCK_FD_BASE so
   they never collide with the file descriptors of the POSIX layer (3..31). */
#ifndef AF_UNSPEC
#define AF_UNSPEC 0
#endif
#ifndef AF_INET
#define AF_INET 2
#endif
#ifndef SOCK_STREAM
#define SOCK_STREAM 1
#endif
#ifndef SOCK_DGRAM
#define SOCK_DGRAM 2
#endif
#ifndef IPPROTO_TCP
#define IPPROTO_TCP 6
#endif
#ifndef IPPROTO_UDP
#define IPPROTO_UDP 17
#endif

#define SOCK_FD_BASE 32
#define SOCK_MAX 32

typedef uint16_t sa_family_t;
typedef uint32_t socklen_t;

#ifndef _K1K_SOCKADDR_DEFINED
#define _K1K_SOCKADDR_DEFINED
struct sockaddr {
    sa_family_t sa_family;
    char sa_data[14];
};
#endif

#ifndef _K1K_SSIZE_T
#define _K1K_SSIZE_T
typedef long k1k_ssize_t;
#endif

int socket(int domain, int type, int protocol);
int bind(int fd, const struct sockaddr *addr, socklen_t len);
int listen(int fd, int backlog);
int accept(int fd, struct sockaddr *addr, socklen_t *len);
int connect(int fd, const struct sockaddr *addr, socklen_t len);
k1k_ssize_t send(int fd, const void *buf, size_t n, int flags);
k1k_ssize_t recv(int fd, void *buf, size_t n, int flags);
k1k_ssize_t sendto(int fd, const void *buf, size_t n, int flags,
                   const struct sockaddr *addr, socklen_t len);
k1k_ssize_t recvfrom(int fd, void *buf, size_t n, int flags,
                     struct sockaddr *addr, socklen_t *len);

/* The POSIX layer (read/write/close) hands descriptors >= SOCK_FD_BASE here. */
k1k_ssize_t k1k_sock_read(int fd, void *buf, size_t n);
k1k_ssize_t k1k_sock_write(int fd, const void *buf, size_t n);
int k1k_sock_close(int fd);

#endif
