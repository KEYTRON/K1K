/* POSIX v4 calendar time: gmtime_r() and friends plus strftime().
 *
 * K1K has no time zone, so localtime() is UTC. The broken-down time comes
 * from Howard Hinnant's civil_from_days, which is exact for the whole
 * proleptic Gregorian calendar and needs no table and no floating point.
 *
 * Only time.h and string.h are used, so the host unit test can compile this
 * file directly. */
#include <time.h>
#include <stddef.h>

static int is_leap(long long y) {
    return (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
}

static const int cum_days[12] = { 0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334 };

struct tm *gmtime_r(const time_t *timep, struct tm *result) {
    long long t, days, secs, z, era, y;
    unsigned doe, yoe, doy, mp, d, m;

    if (!result) return NULL;
    t = timep ? (long long)*timep : 0;
    days = t / 86400;
    secs = t % 86400;
    if (secs < 0) {
        secs += 86400;
        days -= 1;
    }

    /* Shift the epoch to 0000-03-01 so the leap day is the last of a year. */
    z = days + 719468;
    era = (z >= 0 ? z : z - 146096) / 146097;
    doe = (unsigned)(z - era * 146097);
    yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    y = (long long)yoe + era * 400;
    doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    mp = (5 * doy + 2) / 153;
    d = doy - (153 * mp + 2) / 5 + 1;
    m = mp < 10 ? mp + 3 : mp - 9;
    y += (m <= 2);

    result->tm_sec = (int)(secs % 60);
    result->tm_min = (int)((secs / 60) % 60);
    result->tm_hour = (int)(secs / 3600);
    result->tm_mday = (int)d;
    result->tm_mon = (int)m - 1;
    result->tm_year = (int)(y - 1900);
    result->tm_wday = (int)(((days + 4) % 7 + 7) % 7); /* 1970-01-01 was a Thursday */
    result->tm_yday = cum_days[m - 1] + (int)d - 1 + ((m > 2 && is_leap(y)) ? 1 : 0);
    result->tm_isdst = 0;
    return result;
}

struct tm *localtime_r(const time_t *timep, struct tm *result) {
    return gmtime_r(timep, result);
}

static struct tm gmtime_buf;
static struct tm localtime_buf;

struct tm *gmtime(const time_t *timep) {
    return gmtime_r(timep, &gmtime_buf);
}

struct tm *localtime(const time_t *timep) {
    return localtime_r(timep, &localtime_buf);
}

/* One character into s, keeping one byte for the terminator. */
static int put(char *s, size_t max, size_t *n, char c) {
    if (*n + 1 >= max) return 0;
    s[(*n)++] = c;
    return 1;
}

static int put2(char *s, size_t max, size_t *n, int v) {
    if (v < 0) v = 0;
    return put(s, max, n, (char)('0' + (v / 10) % 10)) && put(s, max, n, (char)('0' + v % 10));
}

static int put4(char *s, size_t max, size_t *n, int v) {
    if (v < 0) v = 0;
    if (v > 9999) v = 9999;
    return put(s, max, n, (char)('0' + (v / 1000) % 10)) && put(s, max, n, (char)('0' + (v / 100) % 10))
        && put(s, max, n, (char)('0' + (v / 10) % 10)) && put(s, max, n, (char)('0' + v % 10));
}

static int put_str(char *s, size_t max, size_t *n, const char *t) {
    for (; *t; t++)
        if (!put(s, max, n, *t)) return 0;
    return 1;
}

static const char *const wday_name[7] = { "Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat" };
static const char *const mon_name[12] = { "Jan", "Feb", "Mar", "Apr", "May", "Jun",
                                          "Jul", "Aug", "Sep", "Oct", "Nov", "Dec" };

size_t strftime(char *s, size_t max, const char *fmt, const struct tm *tm) {
    size_t n = 0;

    if (max == 0) return 0;
    for (; *fmt; fmt++) {
        if (*fmt != '%') {
            if (!put(s, max, &n, *fmt)) return 0;
            continue;
        }
        fmt++;
        switch (*fmt) {
        case 'Y':
            if (!put4(s, max, &n, tm->tm_year + 1900)) return 0;
            break;
        case 'm':
            if (!put2(s, max, &n, tm->tm_mon + 1)) return 0;
            break;
        case 'd':
            if (!put2(s, max, &n, tm->tm_mday)) return 0;
            break;
        case 'H':
            if (!put2(s, max, &n, tm->tm_hour)) return 0;
            break;
        case 'M':
            if (!put2(s, max, &n, tm->tm_min)) return 0;
            break;
        case 'S':
            if (!put2(s, max, &n, tm->tm_sec)) return 0;
            break;
        case 'F':
            if (!put4(s, max, &n, tm->tm_year + 1900) || !put(s, max, &n, '-')
                || !put2(s, max, &n, tm->tm_mon + 1) || !put(s, max, &n, '-')
                || !put2(s, max, &n, tm->tm_mday)) return 0;
            break;
        case 'T':
            if (!put2(s, max, &n, tm->tm_hour) || !put(s, max, &n, ':')
                || !put2(s, max, &n, tm->tm_min) || !put(s, max, &n, ':')
                || !put2(s, max, &n, tm->tm_sec)) return 0;
            break;
        case 'a': {
            int w = tm->tm_wday;
            if (w < 0 || w > 6) w = 0;
            if (!put_str(s, max, &n, wday_name[w])) return 0;
            break;
        }
        case 'b': {
            int m = tm->tm_mon;
            if (m < 0 || m > 11) m = 0;
            if (!put_str(s, max, &n, mon_name[m])) return 0;
            break;
        }
        case 'Z':
            if (!put_str(s, max, &n, "UTC")) return 0;
            break;
        case '%':
            if (!put(s, max, &n, '%')) return 0;
            break;
        case '\0':
            if (!put(s, max, &n, '%')) return 0;
            fmt--;
            break;
        default:
            if (!put(s, max, &n, '%') || !put(s, max, &n, *fmt)) return 0;
            break;
        }
    }
    if (n >= max) return 0;
    s[n] = '\0';
    return n;
}
