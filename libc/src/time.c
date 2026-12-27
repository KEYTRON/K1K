#include <time.h>
#include <sys/time.h>
#include <errno.h>
#include <k1k.h>

time_t time(time_t *tloc) {
    time_t now = (time_t)k1kc_time();
    if (tloc) *tloc = now;
    return now;
}

/* CLOCK_REALTIME is the CMOS RTC second plus the sub-second part of the
   monotonic uptime; CLOCK_MONOTONIC is that uptime alone. */
int clock_gettime(clockid_t clk, struct timespec *tp) {
    if (!tp) { errno = EINVAL; return -1; }
    uint64_t ns = k1kc_uptime_ns();
    switch (clk) {
    case CLOCK_REALTIME:
        tp->tv_sec = (time_t)k1kc_time();
        tp->tv_nsec = (long)(ns % 1000000000u);
        return 0;
    case CLOCK_MONOTONIC:
        tp->tv_sec = (time_t)(ns / 1000000000u);
        tp->tv_nsec = (long)(ns % 1000000000u);
        return 0;
    default:
        errno = EINVAL;
        return -1;
    }
}

int gettimeofday(struct timeval *tv, void *tz) {
    (void)tz;
    struct timespec ts;
    if (clock_gettime(CLOCK_REALTIME, &ts) != 0) return -1;
    if (tv) {
        tv->tv_sec = ts.tv_sec;
        tv->tv_usec = ts.tv_nsec / 1000;
    }
    return 0;
}
