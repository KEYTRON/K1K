/* POSIX v4 string utilities: tokenising, case-insensitive comparison and a
 * bounded duplicate. strdup() itself already lives in string.c.
 *
 * Header-only dependencies (string.h, strings.h, stdlib.h), so the host unit
 * test in libc/tests/posix-v4-test.c can compile this file directly. */
#include <string.h>
#include <strings.h>
#include <stdlib.h>

static int in_delim(char c, const char *delim) {
    for (; *delim; delim++)
        if (*delim == c) return 1;
    return 0;
}

char *strtok_r(char *str, const char *delim, char **saveptr) {
    char *s;
    s = str ? str : *saveptr;
    if (!s) return NULL;
    while (*s && in_delim(*s, delim)) s++;
    if (!*s) {
        *saveptr = s;
        return NULL;
    }
    {
        char *tok = s;
        while (*s && !in_delim(*s, delim)) s++;
        if (*s) {
            *s = '\0';
            *saveptr = s + 1;
        } else {
            *saveptr = s;
        }
        return tok;
    }
}

static char *strtok_save;

char *strtok(char *str, const char *delim) {
    return strtok_r(str, delim, &strtok_save);
}

static int lower(int c) {
    return (c >= 'A' && c <= 'Z') ? c + ('a' - 'A') : c;
}

int strcasecmp(const char *s1, const char *s2) {
    const unsigned char *a = (const unsigned char *)s1;
    const unsigned char *b = (const unsigned char *)s2;
    for (;; a++, b++) {
        int d = lower(*a) - lower(*b);
        if (d != 0 || !*a) return d;
    }
}

int strncasecmp(const char *s1, const char *s2, size_t n) {
    const unsigned char *a = (const unsigned char *)s1;
    const unsigned char *b = (const unsigned char *)s2;
    for (; n; n--, a++, b++) {
        int d = lower(*a) - lower(*b);
        if (d != 0 || !*a) return d;
    }
    return 0;
}

char *strndup(const char *s, size_t n) {
    size_t len = strnlen(s, n);
    char *p;
    p = malloc(len + 1);
    if (!p) return NULL;
    memcpy(p, s, len);
    p[len] = '\0';
    return p;
}
