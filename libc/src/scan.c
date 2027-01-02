/* POSIX v5 sscanf() and vsscanf(): formatted input from a string.
 *
 * Nothing here touches a stream, so the file service is not involved and the
 * host unit test in libc/tests/posix-v5-test.c compiles this file directly.
 *
 * Conversions: %d %i %u %o %x %X (with the h, hh, l and ll length modifiers),
 * %s, %c, %[set], %n and %%.  A field width caps how many characters one
 * conversion reads and a leading '*' reads a field without storing it.  The
 * return value counts the conversions stored, or EOF when the input ran out
 * before the first one. */
#include <stdarg.h>
#include <stddef.h>
#include <stdio.h>
#include <ctype.h>
#include "bset.h"

enum { SCAN_LEN_NONE, SCAN_LEN_H, SCAN_LEN_HH, SCAN_LEN_L, SCAN_LEN_LL };

struct scan {
    const char *p;        /* the next unread input character */
    int assigned;         /* conversions stored so far */
};

/* The next element of a %[ ] set: one character, an inclusive range or a
   [:class:].  Returns 0 at the end of the set. */
static int scan_item(const char *set, size_t len, size_t *i,
                     int *lo, int *hi, const char **cls, size_t *cls_len)
{
    size_t p = *i;
    if (p >= len) return 0;
    *cls = NULL;
    *cls_len = 0;

    if (set[p] == '[' && p + 1 < len && set[p + 1] == ':') {
        size_t j = p + 2;
        while (j < len && set[j] != ':') j++;
        if (j + 1 < len && set[j + 1] == ']') {
            *cls = &set[p + 2];
            *cls_len = j - (p + 2);
            *lo = *hi = 0;
            *i = j + 2;
            return 1;
        }
    }

    *lo = *hi = (unsigned char)set[p];
    *i = p + 1;
    /* a range needs a '-' and one more character; a trailing '-' is a literal */
    if (p + 2 < len && set[p + 1] == '-') {
        *hi = (unsigned char)set[p + 2];
        *i = p + 3;
    }
    return 1;
}

static int scan_set_has(const char *set, size_t len, int c)
{
    size_t i = 0;
    int lo, hi;
    const char *cls;
    size_t cls_len;
    while (scan_item(set, len, &i, &lo, &hi, &cls, &cls_len)) {
        if (cls) {
            if (bset_class(cls, cls_len, c)) return 1;
            continue;
        }
        if (lo <= c && c <= hi) return 1;
    }
    return 0;
}

static int scan_digit(int c)
{
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'z') return c - 'a' + 10;
    if (c >= 'A' && c <= 'Z') return c - 'A' + 10;
    return -1;
}

/* Read one integer field the way strtoul does, at most width characters of it
   (0 = no cap).  Returns 0, leaving the input untouched, when the field holds
   no digit at all: that is a matching failure. */
static int scan_read_int(struct scan *s, int base, int width,
                         unsigned long long *value, int *negative)
{
    const char *p = s->p;
    int used = 0;
    int neg = 0;
    unsigned long long v = 0;
    int any = 0;

    if (*p == '+' || *p == '-') {
        neg = (*p == '-');
        p++;
        used++;
    }
    if ((base == 0 || base == 16) && p[0] == '0' && (p[1] == 'x' || p[1] == 'X')
        && scan_digit((unsigned char)p[2]) >= 0 && scan_digit((unsigned char)p[2]) < 16
        && (width == 0 || used + 3 <= width)) {
        p += 2;
        used += 2;
        base = 16;
    } else if (base == 0) {
        base = (*p == '0') ? 8 : 10;
    }

    while (width == 0 || used < width) {
        int d = scan_digit((unsigned char)*p);
        if (d < 0 || d >= base) break;
        any = 1;
        v = v * (unsigned long long)base + (unsigned long long)d;   /* wraps, as scanf may */
        p++;
        used++;
    }
    if (!any) return 0;
    s->p = p;
    *value = v;
    *negative = neg;
    return 1;
}

static int scan_main(const char *str, const char *fmt, va_list ap)
{
    struct scan s;
    int eof = 0;
    s.p = str;
    s.assigned = 0;

    while (*fmt) {
        if (isspace((unsigned char)*fmt)) {
            while (isspace((unsigned char)*s.p)) s.p++;
            fmt++;
            continue;
        }
        if (*fmt != '%') {
            if (*s.p != *fmt) break;          /* a matching failure */
            s.p++;
            fmt++;
            continue;
        }
        fmt++;                                /* past the percent sign */

        int suppress = 0;
        if (*fmt == '*') {
            suppress = 1;
            fmt++;
        }
        int width = 0;
        while (*fmt >= '0' && *fmt <= '9') width = width * 10 + (*fmt++ - '0');
        int len = SCAN_LEN_NONE;
        for (;;) {
            if (*fmt == 'l') {
                len = (len == SCAN_LEN_L) ? SCAN_LEN_LL : SCAN_LEN_L;
                fmt++;
            } else if (*fmt == 'h') {
                len = (len == SCAN_LEN_H) ? SCAN_LEN_HH : SCAN_LEN_H;
                fmt++;
            } else if (*fmt == 'j' || *fmt == 'z' || *fmt == 't') {
                len = SCAN_LEN_LL;
                fmt++;
            } else {
                break;
            }
        }

        int conv = (unsigned char)*fmt;
        switch (conv) {
        case '%':
            if (*s.p != '%') goto done;
            s.p++;
            fmt++;
            continue;

        case 'n': {
            long long consumed = (long long)(s.p - str);
            fmt++;
            if (suppress) continue;
            if (len == SCAN_LEN_LL) *va_arg(ap, long long *) = consumed;
            else if (len == SCAN_LEN_L) *va_arg(ap, long *) = (long)consumed;
            else *va_arg(ap, int *) = (int)consumed;
            continue;
        }

        case 'd': case 'i': case 'u': case 'o': case 'x': case 'X': {
            int base = (conv == 'd' || conv == 'u') ? 10
                     : (conv == 'o') ? 8
                     : (conv == 'x' || conv == 'X') ? 16 : 0;
            unsigned long long v = 0;
            int neg = 0;
            int is_signed = (conv == 'd' || conv == 'i');
            while (isspace((unsigned char)*s.p)) s.p++;
            if (!*s.p) {
                eof = 1;
                goto done;
            }
            if (!scan_read_int(&s, base, width, &v, &neg)) goto done;
            fmt++;
            if (suppress) continue;
            {
                long long sv = neg ? -(long long)v : (long long)v;
                unsigned long long uv = neg ? (0ULL - v) : v;
                switch (len) {
                case SCAN_LEN_HH:
                    if (is_signed) *va_arg(ap, signed char *) = (signed char)sv;
                    else *va_arg(ap, unsigned char *) = (unsigned char)uv;
                    break;
                case SCAN_LEN_H:
                    if (is_signed) *va_arg(ap, short *) = (short)sv;
                    else *va_arg(ap, unsigned short *) = (unsigned short)uv;
                    break;
                case SCAN_LEN_L:
                    if (is_signed) *va_arg(ap, long *) = (long)sv;
                    else *va_arg(ap, unsigned long *) = (unsigned long)uv;
                    break;
                case SCAN_LEN_LL:
                    if (is_signed) *va_arg(ap, long long *) = sv;
                    else *va_arg(ap, unsigned long long *) = uv;
                    break;
                default:
                    if (is_signed) *va_arg(ap, int *) = (int)sv;
                    else *va_arg(ap, unsigned int *) = (unsigned int)uv;
                    break;
                }
            }
            s.assigned++;
            continue;
        }

        case 's': {
            char *out;
            int n = 0;
            fmt++;
            while (isspace((unsigned char)*s.p)) s.p++;
            if (!*s.p) {
                eof = 1;
                goto done;
            }
            out = suppress ? NULL : va_arg(ap, char *);
            while (*s.p && !isspace((unsigned char)*s.p) && (width == 0 || n < width)) {
                if (out) out[n] = *s.p;
                s.p++;
                n++;
            }
            if (out) {
                out[n] = '\0';
                s.assigned++;
            }
            continue;
        }

        case 'c': {
            char *out;
            int want = width ? width : 1;
            int n = 0;
            fmt++;
            if (!*s.p) {
                eof = 1;
                goto done;
            }
            out = suppress ? NULL : va_arg(ap, char *);
            while (n < want && *s.p) {
                if (out) out[n] = *s.p;
                s.p++;
                n++;
            }
            if (out) s.assigned++;
            continue;
        }

        case '[': {
            const char *set = fmt + 1;
            const char *close;
            size_t set_len;
            char *out;
            int negate = 0;
            int n = 0;
            if (*set == '^' || *set == '!') {
                negate = 1;
                set++;
            }
            close = set;
            if (*close == ']') close++;
            while (*close && *close != ']') {
                if (*close == '[' && close[1] == ':') {
                    /* the ] of a [:class:] does not close the set */
                    const char *j = close + 2;
                    while (*j && *j != ':') j++;
                    if (j[0] == ':' && j[1] == ']') close = j + 1;
                }
                close++;
            }
            if (!*close) goto done;         /* an unterminated set */
            set_len = (size_t)(close - set);
            if (!*s.p) {
                eof = 1;
                goto done;
            }
            out = suppress ? NULL : va_arg(ap, char *);
            while (*s.p && (width == 0 || n < width)
                   && scan_set_has(set, set_len, (unsigned char)*s.p) != negate) {
                if (out) out[n] = *s.p;
                s.p++;
                n++;
            }
            if (n == 0) goto done;          /* a matching failure */
            if (out) {
                out[n] = '\0';
                s.assigned++;
            }
            fmt = close + 1;
            continue;
        }

        default:
            goto done;                      /* a conversion we do not know */
        }
    }

done:
    if (s.assigned == 0 && eof) return EOF;
    return s.assigned;
}

int vsscanf(const char *str, const char *fmt, va_list ap)
{
    return scan_main(str, fmt, ap);
}

int sscanf(const char *str, const char *fmt, ...)
{
    va_list ap;
    int r;
    va_start(ap, fmt);
    r = scan_main(str, fmt, ap);
    va_end(ap);
    return r;
}
