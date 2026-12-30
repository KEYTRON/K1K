#ifndef _POLL_H
#define _POLL_H

typedef unsigned long nfds_t;

#define POLLIN 0x001
#define POLLOUT 0x004
#define POLLERR 0x008
#define POLLHUP 0x010
#define POLLNVAL 0x020

struct pollfd {
    int fd;
    short events;
    short revents;
};

/* Wait until one of the descriptors is ready, or timeout_ms expires.
   timeout_ms 0 polls without waiting; a negative timeout is treated as 0. */
int poll(struct pollfd *fds, nfds_t nfds, int timeout_ms);
#endif
