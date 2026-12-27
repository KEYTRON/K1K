#include <time.h>
#include <k1k.h>

time_t time(time_t *tloc) {
    time_t now = (time_t)k1kc_time();
    if (tloc) *tloc = now;
    return now;
}
