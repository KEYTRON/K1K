/* poll() over the descriptors this library knows: the terminal, files and
 * sockets. There is no kernel multiplexer, so readiness is decided from the
 * descriptor itself and the wait is a short sleep loop; a socket is reported
 * writable while it is open, and no data is ever peeked or consumed here.
 */
#include <stddef.h>
#include <stdint.h>
#include <errno.h>

#ifdef K1K_HOST_TEST
#include "../include/k1k.h"
#include "../include/poll.h"
#ifndef SOCK_FD_BASE
#define SOCK_FD_BASE 64
#endif
#else
#include <unistd.h>
#include <poll.h>
#include <sys/socket.h>
#include <k1k.h>
#endif

/* How long one wait step lasts while a timeout is running. */
#define POLL_STEP_MS 5

int poll(struct pollfd *fds, nfds_t nfds, int timeout_ms) {
    if (!fds && nfds > 0) { errno = EINVAL; return -1; }
    if (timeout_ms < 0) timeout_ms = 0;

    uint64_t waited = 0;
    for (;;) {
        int ready = 0;
        for (nfds_t i = 0; i < nfds; i++) {
            struct pollfd *p = &fds[i];
            p->revents = 0;
            if (p->fd < 0) continue;                    /* POSIX: ignored */
            if (!k1k_fd_known(p->fd)) {
                p->revents = POLLNVAL;
                ready++;
                continue;
            }
            short got = 0;
            if (p->fd < 3) {
                /* The console: writing never blocks, reading has no peek. */
                if (p->events & POLLOUT) got |= POLLOUT;
            } else if (p->fd >= SOCK_FD_BASE) {
                /* An open socket: sending is what a caller may do right now. */
                if (p->events & POLLOUT) got |= POLLOUT;
            } else {
                /* A file loaded whole: both directions are always ready. */
                if (p->events & POLLOUT) got |= POLLOUT;
                if (p->events & POLLIN) got |= POLLIN;
            }
            p->revents = got;
            if (got) ready++;
        }
        if (ready > 0 || timeout_ms == 0) return ready;
        if (waited >= (uint64_t)timeout_ms) return 0;
        k1kc_sleep_ms(POLL_STEP_MS);
        waited += POLL_STEP_MS;
    }
}
