/* POSIX v5 number conversion: strtol, strtoul, strtoll and strtoull.
 *
 * One scanner serves all four: leading whitespace, an optional sign, an
 * optional 0x prefix for base 16 (and for base 0, which also reads a leading 0
 * as octal), then digits up to the first character that is not one.  The end
 * pointer is set to the first unconverted character, or back to the start of
 * the string when nothing converted at all.  A value that runs past the target
 * type saturates and reports ERANGE.
 *
 * Header-only dependencies (stdlib.h, ctype.h, errno.h, limits.h), so the host
 * unit test in libc/tests/posix-v5-test.c compiles this file directly. */
#include <stdlib.h>
#include <ctype.h>
#include <errno.h>
#include <limits.h>

static int strtol_digit(int c)
{
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'z') return c - 'a' + 10;
    if (c >= 'A' && c <= 'Z') return c - 'A' + 10;
    return -1;
}

/* Skip whitespace and an optional sign, then decide the base.  Returns the
   first character of the digits and leaves the base in *base_out. */
static const char *strtol_prefix(const char *s, int base, int *negative, int *base_out)
{
    const char *p = s;
    while (isspace((unsigned char)*p)) p++;
    *negative = 0;
    if (*p == '+' || *p == '-') {
        *negative = (*p == '-');
        p++;
    }
    if ((base == 0 || base == 16) && p[0] == '0' && (p[1] == 'x' || p[1] == 'X')
        && strtol_digit((unsigned char)p[2]) >= 0 && strtol_digit((unsigned char)p[2]) < 16) {
        p += 2;
        base = 16;
    } else if (base == 0) {
        base = (*p == '0') ? 8 : 10;
    }
    *base_out = base;
    return p;
}

/* Read digits in the given base into *out, saturating at max.  Every digit is
   consumed even after the value overflowed, so the end pointer still lands on
   the first character that is not a digit. */
static const char *strtol_digits(const char *p, int base, unsigned long long max,
                                 unsigned long long *out, int *any, int *over)
{
    unsigned long long v = 0;
    for (;; p++) {
        int d = strtol_digit((unsigned char)*p);
        if (d < 0 || d >= base) break;
        *any = 1;
        if (*over || v > (max - (unsigned long long)d) / (unsigned long long)base) *over = 1;
        else v = v * (unsigned long long)base + (unsigned long long)d;
    }
    *out = v;
    return p;
}

unsigned long long strtoull(const char *s, char **end, int base)
{
    int negative = 0, any = 0, over = 0, b = base;
    unsigned long long v = 0;
    const char *stop = strtol_digits(strtol_prefix(s, base, &negative, &b), b,
                                     ULLONG_MAX, &v, &any, &over);
    if (end) *end = (char *)(any ? stop : s);
    if (over) {
        errno = ERANGE;
        return ULLONG_MAX;
    }
    return negative ? (0ULL - v) : v;
}

long long strtoll(const char *s, char **end, int base)
{
    int negative = 0, any = 0, over = 0, b = base;
    unsigned long long v = 0;
    const char *start = strtol_prefix(s, base, &negative, &b);
    unsigned long long max = negative ? (unsigned long long)LLONG_MAX + 1u
                                      : (unsigned long long)LLONG_MAX;
    const char *stop = strtol_digits(start, b, max, &v, &any, &over);
    if (end) *end = (char *)(any ? stop : s);
    if (over) {
        errno = ERANGE;
        return negative ? LLONG_MIN : LLONG_MAX;
    }
    if (!negative) return (long long)v;
    if (v == (unsigned long long)LLONG_MAX + 1u) return LLONG_MIN;
    return -(long long)v;
}

unsigned long strtoul(const char *s, char **end, int base)
{
    unsigned long long v = strtoull(s, end, base);
    if (v > (unsigned long long)ULONG_MAX) {
        errno = ERANGE;
        return ULONG_MAX;
    }
    return (unsigned long)v;
}

long strtol(const char *s, char **end, int base)
{
    long long v = strtoll(s, end, base);
    if (v > (long long)LONG_MAX) {
        errno = ERANGE;
        return LONG_MAX;
    }
    if (v < (long long)LONG_MIN) {
        errno = ERANGE;
        return LONG_MIN;
    }
    return (long)v;
}
