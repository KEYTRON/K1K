#ifndef _TIME_H
#define _TIME_H
#include <stddef.h>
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

/* POSIX v4: broken-down calendar time, UTC only on K1K. */
struct tm {
    int tm_sec;   /* 0..60 */
    int tm_min;   /* 0..59 */
    int tm_hour;  /* 0..23 */
    int tm_mday;  /* 1..31 */
    int tm_mon;   /* 0..11 */
    int tm_year;  /* years since 1900 */
    int tm_wday;  /* 0..6, Sunday is 0 */
    int tm_yday;  /* 0..365 */
    int tm_isdst; /* always 0 */
};

clock_t clock(void);   /* milliseconds since boot */
time_t time(time_t *tloc);   /* UTC Unix seconds */
int clock_gettime(clockid_t clk, struct timespec *tp);
/* Sleep for the requested time; *rem is zeroed on return (nothing is left). */
int nanosleep(const struct timespec *req, struct timespec *rem);

struct tm *gmtime(const time_t *timep);
struct tm *gmtime_r(const time_t *timep, struct tm *result);
struct tm *localtime(const time_t *timep);
struct tm *localtime_r(const time_t *timep, struct tm *result);
size_t strftime(char *s, size_t max, const char *fmt, const struct tm *tm);
#endif
