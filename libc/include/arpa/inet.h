#ifndef _K1K_ARPA_INET_H
#define _K1K_ARPA_INET_H
#include <stdint.h>
#include <sys/socket.h>

uint16_t htons(uint16_t v);
uint16_t ntohs(uint16_t v);
uint32_t htonl(uint32_t v);
uint32_t ntohl(uint32_t v);

/* Dotted quad -> network-order address; INADDR_NONE when it does not parse. */
uint32_t inet_addr(const char *s);
/* 1 on success, 0 when the text is not an address, -1 for another family. */
int inet_pton(int af, const char *s, void *dst);
char *inet_ntop(int af, const void *src, char *dst, socklen_t size);

#endif
