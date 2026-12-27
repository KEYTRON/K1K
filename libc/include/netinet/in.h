#ifndef _K1K_NETINET_IN_H
#define _K1K_NETINET_IN_H
#include <stdint.h>
#include <sys/socket.h>

#define INADDR_ANY 0u
#define INADDR_NONE 0xFFFFFFFFu
#define INADDR_LOOPBACK 0x7F000001u

/* s_addr holds the address in network byte order, as its four bytes in
   memory: 10.0.2.2 is { 10, 0, 2, 2 }. */
struct in_addr {
    uint32_t s_addr;
};

struct sockaddr_in {
    sa_family_t sin_family;
    uint16_t sin_port;
    struct in_addr sin_addr;
    unsigned char sin_zero[8];
};

#endif
