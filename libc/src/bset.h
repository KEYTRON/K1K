/* The POSIX character classes of a bracket expression, shared by the %[ ]
 * conversion in scan.c and by the bracket expressions in fnmatch.c.
 *
 * Header-only and static, so every translation unit that includes it gets its
 * own copy; the include guard keeps the host unit test, which compiles both
 * files into one unit, from defining them twice. */
#ifndef K1K_BSET_H
#define K1K_BSET_H

#include <stddef.h>
#include <ctype.h>

static int bset_name_is(const char *name, size_t len, const char *want)
{
    size_t i;
    for (i = 0; i < len; i++)
        if (name[i] != want[i]) return 0;
    return want[i] == '\0';
}

/* Does the character belong to the [:name:] class?  An unknown class matches
   nothing. */
static int bset_class(const char *name, size_t len, int c)
{
    if (bset_name_is(name, len, "alpha")) return isalpha(c);
    if (bset_name_is(name, len, "digit")) return isdigit(c);
    if (bset_name_is(name, len, "alnum")) return isalnum(c);
    if (bset_name_is(name, len, "upper")) return isupper(c);
    if (bset_name_is(name, len, "lower")) return islower(c);
    if (bset_name_is(name, len, "space")) return isspace(c);
    if (bset_name_is(name, len, "xdigit")) return isxdigit(c);
    if (bset_name_is(name, len, "punct")) return ispunct(c);
    if (bset_name_is(name, len, "print")) return isprint(c);
    if (bset_name_is(name, len, "blank")) return c == ' ' || c == '\t';
    if (bset_name_is(name, len, "cntrl")) return (c >= 0 && c < 0x20) || c == 0x7f;
    if (bset_name_is(name, len, "graph")) return isprint(c) && c != ' ';
    return 0;
}

#endif
