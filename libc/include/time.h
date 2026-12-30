#ifndef _TIME_H
#define _TIME_H
typedef long clock_t;
typedef long time_t;
typedef int clockid_t;
#define CLOCKS_PER_SEC 1000
#define CLOCK_REALTIME 0
#define CLOCK_MONOTONIC 1

struct timespec {
    time_t tv_sec;
    long tv_nsec;
};

clock_t clock(void);   /* milliseconds since boot */
time_t time(time_t *tloc);   /* UTC Unix seconds */
int clock_gettime(clockid_t clk, struct timespec *tp);
/* Sleep for the requested time; *rem is zeroed on return (nothing is left). */
int nanosleep(const struct timespec *req, struct timespec *rem);
#endif
