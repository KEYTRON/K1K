/* POSIX v4 option parsing: getopt() with its four globals.
 *
 * Supports bundled flags (-ab), an argument in the next element (-f val) or
 * attached to the flag (-fval), "--" as the end of options and a leading
 * ':' in optstring, which makes a missing argument return ':' instead of
 * '?' and silences the diagnostic. Assigning optind = 1 (or 0) restarts the
 * scan, which is what a second pass over the same argv needs.
 *
 * Only unistd.h and string.h are used, so the host unit test can compile
 * this file directly. */
#include <unistd.h>
#include <string.h>

char *optarg = NULL;
int optind = 1;
int opterr = 1;
int optopt = 0;

/* Index of the next character inside argv[optind], and the optind it was
   computed for, so a reset of optind restarts the scan at a fresh element. */
static int next_char = 1;
static int seen_optind = 1;

static void complain(const char *argv0, int c, int missing) {
    char buf[96];
    size_t n = 0;
    const char *p;
    if (!opterr) return;
    for (p = argv0 ? argv0 : "getopt"; *p && n < 40; p++) buf[n++] = *p;
    if (missing) {
        const char *m = ": option requires an argument -- ";
        for (p = m; *p; p++) buf[n++] = *p;
    } else {
        const char *m = ": invalid option -- ";
        for (p = m; *p; p++) buf[n++] = *p;
    }
    buf[n++] = (char)c;
    buf[n++] = '\n';
    (void)!write(2, buf, n);
}

static void advance(void) {
    optind++;
    next_char = 1;
    seen_optind = optind;
}

int getopt(int argc, char *const argv[], const char *optstring) {
    const char *os = optstring;
    int silent = 0;

    if (*os == ':') {
        silent = 1;
        os++;
    }
    optarg = NULL;
    if (optind == 0) { /* a full restart, mid-element state included */
        next_char = 1;
        seen_optind = 0;
    }
    if (optind < 1) optind = 1;
    if (seen_optind != optind) {
        seen_optind = optind;
        next_char = 1;
    }

    for (;;) {
        const char *arg;
        int c;
        const char *p;

        if (optind >= argc) return -1;
        arg = argv[optind];
        if (!arg || arg[0] != '-' || arg[1] == '\0') return -1; /* not an option */
        if (arg[1] == '-' && arg[2] == '\0') { /* "--" ends the options */
            advance();
            return -1;
        }
        c = (unsigned char)arg[next_char];
        if (c == '\0') { /* the rest of this element was consumed */
            advance();
            continue;
        }
        next_char++;
        p = (c == ':') ? NULL : strchr(os, c);
        if (!p) {
            optopt = c;
            if (!silent) complain(argv[0], c, 0);
            if (arg[next_char] == '\0') advance();
            return '?';
        }
        if (p[1] == ':') {
            if (arg[next_char] != '\0') {
                optarg = (char *)arg + next_char;
                advance();
                return c;
            }
            if (optind + 1 < argc && argv[optind + 1]) {
                optarg = argv[optind + 1];
                advance();
                advance();
                return c;
            }
            optopt = c;
            advance();
            if (silent) return ':';
            complain(argv[0], c, 1);
            return '?';
        }
        if (arg[next_char] == '\0') advance();
        return c;
    }
}
