#ifndef _TIME_H
#define _TIME_H
typedef long clock_t;
typedef long time_t;
#define CLOCKS_PER_SEC 1000
clock_t clock(void);   /* milliseconds since boot */
time_t time(time_t *tloc);   /* UTC Unix seconds */
#endif
