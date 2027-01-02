/* POSIX v5 fnmatch(): shell-style pattern matching.
 *
 * The matcher is iterative: the last star is the only backtrack point, so a
 * long string costs no stack.  With FNM_PATHNAME a slash in the string must
 * line up with a slash in the pattern, which is checked by matching one path
 * component at a time; inside a component there is no slash left to worry
 * about.
 *
 * Header-only dependencies (fnmatch.h, string.h, ctype.h), so the host unit
 * test in libc/tests/posix-v5-test.c compiles this file directly. */
#include <fnmatch.h>
#include <stddef.h>
#include <string.h>
#include <ctype.h>
#include "bset.h"

/* The next element of a bracket expression: one character, an inclusive range
   or a [:class:].  Returns 0 at the end of the set.  A backslash escapes the
   character after it unless noescape is set. */
static int fnm_item(const char *set, size_t len, size_t *i, int noescape,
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
    p++;
    if (!noescape && *lo == '\\' && p < len) {
        *lo = *hi = (unsigned char)set[p];
        p++;
    }
    *i = p;
    /* a range needs a '-' and one more character; a trailing '-' is a literal,
       and so is one whose other end is a [:class:] rather than a character */
    if (p + 1 < len && set[p] == '-'
        && !(p + 2 < len && set[p + 1] == '[' && set[p + 2] == ':')) {
        size_t q = p + 1;
        int d = (unsigned char)set[q];
        q++;
        if (!noescape && d == '\\' && q < len) {
            d = (unsigned char)set[q];
            q++;
        }
        *hi = d;
        *i = q;
    }
    return 1;
}

/* Is the character a member of the bracket expression? */
static int fnm_set_match(const char *set, size_t len, int c, int noescape)
{
    size_t i = 0;
    int lo, hi;
    const char *cls;
    size_t cls_len;
    while (fnm_item(set, len, &i, noescape, &lo, &hi, &cls, &cls_len)) {
        if (cls) {
            if (bset_class(cls, cls_len, c)) return 1;
            continue;
        }
        if (lo <= c && c <= hi) return 1;
    }
    return 0;
}

/* Where the path component of the pattern that starts at p ends: the next
   slash outside a bracket expression, escaped or not, or the end of the
   pattern.  *sep says how many characters that separator takes: 0 at the end
   of the pattern, 1 for a plain slash and 2 for an escaped one. */
static const char *fnm_component_end(const char *p, const char *pe, int flags, size_t *sep)
{
    int noescape = (flags & FNM_NOESCAPE) != 0;
    while (p < pe) {
        if (*p == '\\' && !noescape) {
            if (p + 1 < pe && p[1] == '/') {
                *sep = 2;
                return p;
            }
            p += 2;
            if (p > pe) p = pe;
            continue;
        }
        if (*p == '[') {
            const char *q = p + 1;
            if (q < pe && (*q == '!' || *q == '^')) q++;
            if (q < pe && *q == ']') q++;
            while (q < pe && *q != ']') {
                if (*q == '\\' && !noescape) {
                    q++;
                } else if (*q == '[' && q + 1 < pe && q[1] == ':') {
                    /* the ] of a [:class:] does not close the set */
                    const char *j = q + 2;
                    while (j < pe && *j != ':') j++;
                    if (j + 1 < pe && j[1] == ']') q = j + 1;
                }
                q++;
            }
            if (q >= pe) {
                p++;   /* an unterminated bracket is an ordinary '[' */
                continue;
            }
            p = q + 1;
            continue;
        }
        if (*p == '/') {
            *sep = 1;
            return p;
        }
        p++;
    }
    *sep = 0;
    return p;
}

/* FNM_PERIOD: nothing but a literal period matches a period that opens a path
   component. */
static int fnm_period_blocked(const char *s, const char *start, int flags)
{
    return (flags & FNM_PERIOD) && *s == '.' && s == start;
}

/* Match one pattern element against one string character.  Both pointers
   advance on a match. */
static int fnm_element(const char **pp, const char *pe, const char **sp, const char *se,
                       const char *start, int flags)
{
    const char *p = *pp;
    int noescape = (flags & FNM_NOESCAPE) != 0;
    int pathname = (flags & FNM_PATHNAME) != 0;
    int c = (unsigned char)*p;
    int t = (unsigned char)**sp;
    (void)se;

    if (c == '\\' && !noescape) {
        p++;
        if (p == pe) return 0;   /* a trailing backslash matches nothing */
        if ((unsigned char)*p != t) return 0;
        *pp = p + 1;
        (*sp)++;
        return 1;
    }
    if (c == '?') {
        if (pathname && t == '/') return 0;
        if (fnm_period_blocked(*sp, start, flags)) return 0;
        *pp = p + 1;
        (*sp)++;
        return 1;
    }
    if (c == '[') {
        const char *q = p + 1;
        const char *set;
        size_t set_len;
        int negate = 0;
        if (q < pe && (*q == '!' || *q == '^')) {
            negate = 1;
            q++;
        }
        set = q;
        if (q < pe && *q == ']') q++;
        while (q < pe && *q != ']') {
            if (*q == '\\' && !noescape) {
                q++;
            } else if (*q == '[' && q + 1 < pe && q[1] == ':') {
                /* the ] of a [:class:] does not close the set */
                const char *j = q + 2;
                while (j < pe && *j != ':') j++;
                if (j + 1 < pe && j[1] == ']') q = j + 1;
            }
            q++;
        }
        if (q >= pe) {
            /* an unterminated bracket expression is an ordinary '[' */
            if (t != '[') return 0;
            *pp = p + 1;
            (*sp)++;
            return 1;
        }
        set_len = (size_t)(q - set);
        if (pathname && t == '/') return 0;
        if (fnm_period_blocked(*sp, start, flags)) return 0;
        if (fnm_set_match(set, set_len, t, noescape) == negate) return 0;
        *pp = q + 1;
        (*sp)++;
        return 1;
    }
    if (c != t) return 0;
    *pp = p + 1;
    (*sp)++;
    return 1;
}

/* One pattern segment [p, pe) against one string segment [s, se).  No slash
   can appear inside either when FNM_PATHNAME brought us here, so the plain
   last-star-wins walk is all the matching there is to do. */
static int fnm_segment(const char *p, const char *pe, const char *s, const char *se, int flags)
{
    const char *start = s;
    const char *star_p = NULL;   /* the pattern just after the last star */
    const char *star_s = NULL;   /* how far that star has eaten */

    for (;;) {
        if (p == pe) {
            if (s == se) return 0;
        } else if (*p == '*') {
            const char *q = p;
            while (q < pe && *q == '*') q++;
            /* a star never stands where a leading period is: not even by
               matching nothing, which is what the reference implementation
               does too */
            if (fnm_period_blocked(s, start, flags)) return FNM_NOMATCH;
            star_p = q;
            star_s = s;
            p = q;
            continue;
        } else if (s != se) {
            const char *np = p, *ns = s;
            if (fnm_element(&np, pe, &ns, se, start, flags)) {
                p = np;
                s = ns;
                continue;
            }
        }
        /* no match here: let the last star eat one more character */
        if (!star_p || star_s == se) return FNM_NOMATCH;
        if ((flags & FNM_PATHNAME) && *star_s == '/') return FNM_NOMATCH;
        if (fnm_period_blocked(star_s, start, flags)) return FNM_NOMATCH;
        star_s++;
        s = star_s;
        p = star_p;
    }
}

int fnmatch(const char *pattern, const char *string, int flags)
{
    const char *pend, *send;

    if (!pattern || !string) return FNM_NOMATCH;
    pend = pattern + strlen(pattern);
    send = string + strlen(string);

    if (!(flags & FNM_PATHNAME)) {
        return fnm_segment(pattern, pend, string, send, flags);
    }

    for (;;) {
        size_t sep = 0;
        const char *p = fnm_component_end(pattern, pend, flags, &sep);
        const char *s = string;
        while (s < send && *s != '/') s++;
        if (fnm_segment(pattern, p, string, s, flags) != 0) return FNM_NOMATCH;
        if (sep == 0 && s == send) return 0;
        if (sep == 0 || s == send) return FNM_NOMATCH;
        pattern = p + sep;
        string = s + 1;
    }
}
