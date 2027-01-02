/* Host unit test for the POSIX v5 layer: strtol/strtoul/strtoll/strtoull,
 * realpath, stream position and pushback, sscanf/vsscanf and fnmatch.
 *
 * The sources under test are compiled straight into this file, the way
 * libc/tests/posix-v4-test.c does it, so the real implementations are what
 * runs here.  The stream calls are the k1k_stream_* half of <stdio.h>: the
 * public fseek(), rewind(), ferror(), clearerr() and ungetc() in stdio.c are
 * one-line forwarders to them, and stdio.c itself cannot be compiled here
 * because its FILE is K1K's own stream object.
 *
 *   cc -O1 -Wall -Wextra -o build/libc/posix-v5-test libc/tests/posix-v5-test.c
 */
#include <stdio.h>
#include <stdarg.h>
#include <string.h>
#include <stdlib.h>
#include <stddef.h>
#include <errno.h>
#include <limits.h>
#include <sys/stat.h>
#include <unistd.h>

#include "../src/strtol.c"
#include "../src/scan.c"
#include "../src/fnmatch.c"
#include "../src/realpath.c"
#include "../src/stdio_file.h"
#include "../src/stream.c"

static int failures;

static void check(int ok, const char *what)
{
    printf("%s %s\n", ok ? "ok  " : "FAIL", what);
    if (!ok) failures++;
}

static int vsscanf_wrap(const char *s, const char *fmt, ...)
{
    va_list ap;
    int r;
    va_start(ap, fmt);
    r = vsscanf(s, fmt, ap);
    va_end(ap);
    return r;
}

static unsigned char sample[] = "0123456789abcdef";

static struct K1KFile file_stream(void)
{
    struct K1KFile f;
    f.kind = 3;
    f.data = sample;
    f.len = sizeof sample - 1;
    f.pos = 0;
    f.eof = 0;
    f.err = 0;
    f.ungot = -1;
    return f;
}

int main(void)
{
    /* ---- strtol / strtoul / strtoll / strtoull ---- */
    {
        char *end;
        errno = 0;
        check(strtol("  -0x1f", &end, 0) == -31 && *end == '\0', "strtol: base 0, hex, sign and spaces");
        check(strtol("017", &end, 0) == 15 && *end == '\0', "strtol: base 0 reads a leading 0 as octal");
        check(strtol("17", &end, 10) == 17 && *end == '\0', "strtol: base 10");
        check(strtol("ff", &end, 16) == 255 && *end == '\0', "strtol: base 16");
        check(strtol("0x1f", &end, 16) == 31 && *end == '\0', "strtol: base 16 accepts a 0x prefix");
        check(strtol("z", &end, 10) == 0 && end && *end == 'z', "strtol: end points back at the start when nothing converts");
        check(strtol("12ab", &end, 10) == 12 && *end == 'a', "strtol: stops at the first non-digit");
        check(strtol("  +42", NULL, 10) == 42, "strtol: accepts a plus sign");
        check(strtol("-9223372036854775808", NULL, 10) == LONG_MIN, "strtol: takes LONG_MIN exactly");
        errno = 0;
        check(strtol("9223372036854775808", NULL, 10) == LONG_MAX && errno == ERANGE, "strtol: saturates at LONG_MAX with ERANGE");
        errno = 0;
        check(strtol("-9223372036854775809", NULL, 10) == LONG_MIN && errno == ERANGE, "strtol: saturates at LONG_MIN with ERANGE");

        check(strtoul("4294967295", NULL, 10) == 4294967295UL, "strtoul: a plain value");
        check(strtoul("-1", NULL, 10) == ULONG_MAX, "strtoul: negates modulo the range");
        errno = 0;
        check(strtoul("18446744073709551616", NULL, 10) == ULONG_MAX && errno == ERANGE, "strtoul: saturates with ERANGE");

        check(strtoll("-9223372036854775808", NULL, 10) == LLONG_MIN, "strtoll: takes LLONG_MIN");
        check(strtoull("18446744073709551615", NULL, 10) == ULLONG_MAX, "strtoull: takes ULLONG_MAX");
        errno = 0;
        check(strtoull("18446744073709551616", NULL, 10) == ULLONG_MAX && errno == ERANGE, "strtoull: saturates with ERANGE");
        check(strtoll("  0b", &end, 2) == 0 && *end == 'b', "strtoll: base 2 stops at the first non-digit");
    }

    /* ---- realpath ---- */
    {
        char buf[1024], cwd[1024], parent[1024];
        check(getcwd(cwd, sizeof cwd) != NULL, "realpath: the host reports a working directory");
        check(realpath(".", buf) != NULL && strcmp(buf, cwd) == 0, "realpath: . is the working directory");
        check(realpath(".//./", buf) != NULL && strcmp(buf, cwd) == 0, "realpath: collapses . and runs of slashes");
        check(realpath("/", buf) != NULL && strcmp(buf, "/") == 0, "realpath: / is /");
        check(realpath("/../..", buf) != NULL && strcmp(buf, "/") == 0, "realpath: clamps .. at the root");
        check(realpath("..", parent) != NULL && strcmp(parent, cwd) != 0, "realpath: .. leaves the directory");
        check(realpath("../.", buf) != NULL && strcmp(buf, parent) == 0, "realpath: ../. is the parent");
        {
            char *heap = realpath(".", NULL);
            check(heap != NULL && strcmp(heap, cwd) == 0, "realpath: allocates when resolved is NULL");
            free(heap);
        }
        errno = 0;
        check(realpath("/no/such/path/at/all", buf) == NULL && errno == ENOENT, "realpath: fails on a path that does not exist");
        errno = 0;
        check(realpath(NULL, buf) == NULL && errno == EINVAL, "realpath: rejects a NULL path");
    }

    /* ---- fseek / rewind / ferror / clearerr / ungetc ---- */
    {
        struct K1KFile f = file_stream();
        struct K1KFile tty = { 1, NULL, 0, 0, 0, 0, -1 };
        int c = -1;

        check(k1k_stream_ungetc('X', &f) == 'X', "ungetc: pushes a byte back");
        check(k1k_stream_pop(&f, &c) == 1 && c == 'X', "ungetc: the pushed byte comes back first");
        check(k1k_stream_pop(&f, &c) == 0, "ungetc: nothing is queued twice");
        check(k1k_stream_ungetc('X', &f) == 'X' && k1k_stream_ungetc('Y', &f) == EOF, "ungetc: a second pushback fails");
        check(k1k_stream_ungetc(EOF, &f) == EOF, "ungetc: EOF cannot be pushed back");

        f = file_stream();
        check(k1k_stream_seek(&f, 4, SEEK_SET) == 0 && f.pos == 4, "fseek: SEEK_SET");
        check(k1k_stream_seek(&f, 2, SEEK_CUR) == 0 && f.pos == 6, "fseek: SEEK_CUR");
        check(k1k_stream_seek(&f, -1, SEEK_END) == 0 && f.pos == 15, "fseek: SEEK_END");
        errno = 0;
        check(k1k_stream_seek(&f, -1, SEEK_SET) == -1 && errno == EINVAL, "fseek: refuses a negative position");
        errno = 0;
        check(k1k_stream_seek(&f, 1, SEEK_END) == -1 && errno == EINVAL, "fseek: refuses a position past the end");
        errno = 0;
        check(k1k_stream_seek(&f, 0, 99) == -1 && errno == EINVAL, "fseek: refuses an unknown whence");
        f.eof = 1;
        check(k1k_stream_seek(&f, 0, SEEK_SET) == 0 && f.eof == 0, "fseek: clears the end-of-file flag");
        k1k_stream_rewind(&f);
        check(f.pos == 0 && f.eof == 0 && f.err == 0, "rewind: back to the start with clean flags");

        f = file_stream();
        f.err = 1;
        f.eof = 1;
        check(k1k_stream_ferror(&f) == 1, "ferror: reports the sticky flag");
        k1k_stream_clearerr(&f);
        check(k1k_stream_ferror(&f) == 0 && f.eof == 0, "clearerr: clears both flags");

        errno = 0;
        check(k1k_stream_seek(&tty, 0, SEEK_SET) == -1 && errno == ESPIPE, "fseek: the terminal is not seekable");
        check(k1k_stream_ungetc('x', &tty) == EOF, "ungetc: a write stream takes nothing back");
    }

    /* ---- sscanf / vsscanf ---- */
    {
        int a = 0, b = 0, n = -1;
        unsigned u = 0;
        long l = 0;
        unsigned long ul = 0;
        long long ll = 0;
        char word[32];
        char two[4];

        check(sscanf("42 7", "%d %d", &a, &b) == 2 && a == 42 && b == 7, "sscanf: %d %d");
        check(sscanf("  -42", "%d", &a) == 1 && a == -42, "sscanf: %d skips whitespace and reads a sign");
        check(sscanf("0x1f", "%i", &a) == 1 && a == 31, "sscanf: %i reads a hex prefix");
        check(sscanf("017", "%i", &a) == 1 && a == 15, "sscanf: %i reads a leading 0 as octal");
        check(sscanf("4294967295", "%u", &u) == 1 && u == 4294967295u, "sscanf: %u");
        check(sscanf("ff", "%x", &u) == 1 && u == 255u, "sscanf: %x");
        check(sscanf("FF", "%X", &u) == 1 && u == 255u, "sscanf: %X");
        check(sscanf("17", "%o", &u) == 1 && u == 15u, "sscanf: %o");
        check(sscanf("123456789", "%ld", &l) == 1 && l == 123456789L, "sscanf: %ld");
        check(sscanf("123456789", "%lu", &ul) == 1 && ul == 123456789UL, "sscanf: %lu");
        check(sscanf("-9223372036854775808", "%lld", &ll) == 1 && ll == LLONG_MIN, "sscanf: %lld");
        check(sscanf("hello world", "%s %s", word, two) == 2
              && strcmp(word, "hello") == 0 && strcmp(two, "world") == 0, "sscanf: %s");
        check(sscanf("abcdef", "%3s", word) == 1 && strcmp(word, "abc") == 0, "sscanf: %s with a field width");
        check(sscanf("xy", "%c%c", two, two + 1) == 2 && two[0] == 'x' && two[1] == 'y', "sscanf: %c reads one character each");
        check(sscanf("abc", "%n", &n) == 0 && n == 0, "sscanf: %n reports the position without counting");
        check(sscanf("ab12", "%[a-z]%d", word, &a) == 2 && strcmp(word, "ab") == 0 && a == 12, "sscanf: %[a-z] then %d");
        check(sscanf("ab12", "%[^0-9]%d", word, &a) == 2 && strcmp(word, "ab") == 0 && a == 12, "sscanf: %[^0-9] negates the set");
        check(sscanf("12ab", "%[[:digit:]]%s", word, two) == 2 && strcmp(word, "12") == 0, "sscanf: a character class in a set");
        check(sscanf("x=7", "%*[a-z]=%d", &a) == 1 && a == 7, "sscanf: * suppresses an assignment");
        check(sscanf("12ab", "%2d%2s", &a, word) == 2 && a == 12 && strcmp(word, "ab") == 0, "sscanf: a width caps one conversion");
        check(sscanf("abc", "%3s%n", word, &n) == 1 && strcmp(word, "abc") == 0 && n == 3, "sscanf: %n after a conversion");
        check(sscanf("nope", "%d", &a) == 0, "sscanf: a matching failure returns what was stored");
        check(sscanf("", "%d", &a) == EOF, "sscanf: an empty input is EOF");
        check(sscanf("42", "%d %d", &a, &b) == 1 && a == 42, "sscanf: the input running out stops the scan");
        check(sscanf("100%", "%d%%", &a) == 1 && a == 100, "sscanf: %% matches a literal percent sign");
        check(vsscanf_wrap("7 8", "%d %d", &a, &b) == 2 && a == 7 && b == 8, "vsscanf: the same through a va_list");
    }

    /* ---- fnmatch ---- */
    {
        check(fnmatch("abc", "abc", 0) == 0, "fnmatch: a literal pattern matches itself");
        check(fnmatch("abc", "abd", 0) == FNM_NOMATCH, "fnmatch: a literal pattern rejects another string");
        check(fnmatch("*", "anything", 0) == 0, "fnmatch: * matches everything");
        check(fnmatch("*", "", 0) == 0, "fnmatch: * matches the empty string");
        check(fnmatch("a*", "abc", 0) == 0, "fnmatch: a trailing star");
        check(fnmatch("*c", "abc", 0) == 0, "fnmatch: a leading star");
        check(fnmatch("a*c", "abbbc", 0) == 0, "fnmatch: a star in the middle");
        check(fnmatch("a*c", "abbb", 0) == FNM_NOMATCH, "fnmatch: a star still needs the tail");
        check(fnmatch("a?c", "abc", 0) == 0, "fnmatch: ? matches one character");
        check(fnmatch("a?c", "ac", 0) == FNM_NOMATCH, "fnmatch: ? does not match nothing");
        check(fnmatch("[abc]d", "bd", 0) == 0, "fnmatch: a bracket expression");
        check(fnmatch("[abc]d", "dd", 0) == FNM_NOMATCH, "fnmatch: a bracket expression rejects a non-member");
        check(fnmatch("[a-z]*", "readme", 0) == 0, "fnmatch: a range in a bracket expression");
        check(fnmatch("[!a-z]*", "readme", 0) == FNM_NOMATCH, "fnmatch: ! negates a bracket expression");
        check(fnmatch("[^a-z]*", "Readme", 0) == 0, "fnmatch: ^ negates a bracket expression");
        check(fnmatch("[[:digit:]]", "7", 0) == 0, "fnmatch: a character class");
        check(fnmatch("[[:digit:]]", "x", 0) == FNM_NOMATCH, "fnmatch: a character class rejects a non-member");
        check(fnmatch("[]x]", "]", 0) == 0, "fnmatch: a leading ] is a member of the set");
        check(fnmatch("a/b", "a/b", FNM_PATHNAME) == 0, "fnmatch: FNM_PATHNAME with a literal slash");
        check(fnmatch("a*b", "a/b", FNM_PATHNAME) == FNM_NOMATCH, "fnmatch: FNM_PATHNAME keeps * off the slash");
        check(fnmatch("a*b", "a/b", 0) == 0, "fnmatch: without FNM_PATHNAME * crosses a slash");
        check(fnmatch("a?b", "a/b", FNM_PATHNAME) == FNM_NOMATCH, "fnmatch: FNM_PATHNAME keeps ? off the slash");
        check(fnmatch("a[/]b", "a/b", FNM_PATHNAME) == FNM_NOMATCH, "fnmatch: FNM_PATHNAME keeps a bracket off the slash");
        check(fnmatch("*/*", "a/b/c", FNM_PATHNAME) == FNM_NOMATCH, "fnmatch: FNM_PATHNAME matches component by component");
        check(fnmatch("*/*", "a/b", FNM_PATHNAME) == 0, "fnmatch: two components match two stars");
        check(fnmatch(".hidden", ".hidden", FNM_PERIOD) == 0, "fnmatch: FNM_PERIOD with a literal period");
        check(fnmatch("*", ".hidden", FNM_PERIOD) == FNM_NOMATCH, "fnmatch: FNM_PERIOD keeps * off a leading period");
        check(fnmatch("?hidden", ".hidden", FNM_PERIOD) == FNM_NOMATCH, "fnmatch: FNM_PERIOD keeps ? off a leading period");
        check(fnmatch("*", "a.hidden", FNM_PERIOD) == 0, "fnmatch: FNM_PERIOD only guards the leading period");
        check(fnmatch("*.", ".", FNM_PERIOD) == FNM_NOMATCH, "fnmatch: a star never stands on a leading period");
        check(fnmatch("a\\/b", "a/b", FNM_PATHNAME) == 0, "fnmatch: an escaped slash still separates components");
        check(fnmatch("[.]hidden", ".hidden", FNM_PERIOD) == FNM_NOMATCH, "fnmatch: FNM_PERIOD keeps a bracket off a leading period too");
        check(fnmatch("[", "[", 0) == 0, "fnmatch: an unterminated bracket is an ordinary character");
        check(fnmatch("*", ".hidden", 0) == 0, "fnmatch: without FNM_PERIOD * matches a leading period");
        check(fnmatch("a\\*b", "a*b", 0) == 0, "fnmatch: a backslash escapes a star");
        check(fnmatch("a\\*b", "axb", 0) == FNM_NOMATCH, "fnmatch: an escaped star is literal");
        check(fnmatch("a\\*b", "a*b", FNM_NOESCAPE) == FNM_NOMATCH, "fnmatch: FNM_NOESCAPE makes a backslash literal");
        check(fnmatch("a\\*b", "a\\xb", FNM_NOESCAPE) == 0, "fnmatch: FNM_NOESCAPE reads the backslash as a character");
        check(fnmatch("", "", 0) == 0, "fnmatch: the empty pattern matches the empty string");
        check(fnmatch("", "x", 0) == FNM_NOMATCH, "fnmatch: the empty pattern matches nothing else");
    }

    if (failures) {
        printf("posix-v5-test: %d failure(s)\n", failures);
        return 1;
    }
    printf("posix-v5-test: all passed\n");
    return 0;
}
