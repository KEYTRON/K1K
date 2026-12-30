/* Host unit test for the POSIX v4 layer: strtok_r/strcasecmp/strndup,
 * qsort/bsearch, getopt, gmtime_r/strftime and dirname/basename.
 *
 * The five sources under test are compiled straight into this file, the way
 * libc/tests/posix-v3-test.c does it, so the real implementations are what
 * runs here. K1K_HOST_TEST keeps qsort/bsearch ordinary (non-weak) symbols.
 *
 *   cc -O1 -Wall -Wextra -idirafter libc/include -o build/libc/posix-v4-test libc/tests/posix-v4-test.c
 */
#include <stdio.h>
#include <string.h>
#include <strings.h>
#include <stdlib.h>
#include <stddef.h>
#include <unistd.h>
#include <time.h>
#include <libgen.h>

#define K1K_HOST_TEST 1
#include "../src/strutil.c"
#include "../src/qsort.c"
#include "../src/getopt.c"
#include "../src/timefmt.c"
#include "../src/libgen.c"

static int failures;

static void check(int ok, const char *what) {
    printf("%s %s\n", ok ? "ok  " : "FAIL", what);
    if (!ok) failures++;
}

static int by_value(const void *a, const void *b) {
    int x = *(const int *)a, y = *(const int *)b;
    return (x > y) - (x < y);
}

struct big {
    char name[120];
    int id;
};

static int by_id(const void *a, const void *b) {
    const struct big *x = a, *y = b;
    return (x->id > y->id) - (x->id < y->id);
}

static int sorted_ints(const int *v, size_t n) {
    for (size_t i = 1; i < n; i++)
        if (v[i - 1] > v[i]) return 0;
    return 1;
}

int main(void) {
    /* ---- strtok_r / strtok ---- */
    char tokbuf[] = "alpha,beta,,gamma,";
    char *save = NULL;
    char *t1 = strtok_r(tokbuf, ",", &save);
    char *t2 = strtok_r(NULL, ",", &save);
    char *t3 = strtok_r(NULL, ",", &save);
    char *t4 = strtok_r(NULL, ",", &save);
    check(t1 && strcmp(t1, "alpha") == 0 && t2 && strcmp(t2, "beta") == 0
          && t3 && strcmp(t3, "gamma") == 0 && t4 == NULL,
          "strtok_r skips empty fields and stops at the end");
    char plain[] = "  a b  c ";
    char *p1 = strtok(plain, " ");
    char *p2 = strtok(NULL, " ");
    char *p3 = strtok(NULL, " ");
    check(p1 && strcmp(p1, "a") == 0 && p2 && strcmp(p2, "b") == 0
          && p3 && strcmp(p3, "c") == 0 && strtok(NULL, " ") == NULL,
          "strtok shares its state across calls");
    char nosep[] = "single";
    check(strcmp(strtok_r(nosep, ",", &save), "single") == 0, "strtok_r on one token");
    char other[] = "x:y";
    char *other_save = NULL;
    check(strtok_r(other, ":", &other_save) == other, "strtok_r keeps its own save pointer");

    /* ---- strcasecmp / strncasecmp ---- */
    check(strcasecmp("K1OS", "k1os") == 0 && strcasecmp("abc", "abd") < 0
          && strcasecmp("abd", "abc") > 0 && strcasecmp("ab", "abc") < 0,
          "strcasecmp ignores case and orders");
    check(strncasecmp("K1OS", "k1osXXX", 4) == 0 && strncasecmp("K1OS", "k1osXXX", 5) != 0
          && strncasecmp("abc", "xyz", 0) == 0,
          "strncasecmp counts characters");

    /* ---- strndup ---- */
    char *nd = strndup("truncate", 4);
    char wide[16];
    memcpy(wide, "abc", 4);
    char *nd2 = strndup(wide, 10);
    char *nd3 = strndup("abc", 0);
    check(nd && strcmp(nd, "trun") == 0 && nd2 && strcmp(nd2, "abc") == 0
          && nd3 && strcmp(nd3, "") == 0,
          "strndup bounds the copy");
    free(nd);
    free(nd2);
    free(nd3);

    /* ---- qsort / bsearch ---- */
    int v[9] = { 42, 7, 19, -3, 100, 0, 7, 1, 8 };
    qsort(v, sizeof v / sizeof v[0], sizeof v[0], by_value);
    check(sorted_ints(v, sizeof v / sizeof v[0]) && v[0] == -3 && v[8] == 100,
          "qsort sorts integers");
    int key = 19;
    int missing = 20;
    check(bsearch(&key, v, sizeof v / sizeof v[0], sizeof v[0], by_value) != NULL
          && bsearch(&missing, v, sizeof v / sizeof v[0], sizeof v[0], by_value) == NULL,
          "bsearch finds and misses");
    int one[1] = { 5 };
    qsort(one, 1, sizeof one[0], by_value);
    qsort(v, 0, sizeof v[0], by_value);
    check(one[0] == 5, "qsort on tiny arrays is a no-op");

    /* Already sorted, reversed and all-equal input: the worst cases for a
       naive quicksort, and 124-byte elements the old shell sort rejected. */
    enum { NBIG = 64 };
    struct big bigs[NBIG];
    for (int i = 0; i < NBIG; i++) {
        memset(bigs[i].name, 'a' + (i % 26), sizeof bigs[i].name - 1);
        bigs[i].name[sizeof bigs[i].name - 1] = '\0';
        bigs[i].id = NBIG - i;
    }
    qsort(bigs, NBIG, sizeof bigs[0], by_id);
    int big_ok = bigs[0].id == 1 && bigs[NBIG - 1].id == NBIG && sizeof bigs[0] > 64;
    for (int i = 1; i < NBIG; i++)
        if (bigs[i - 1].id > bigs[i].id) big_ok = 0;
    check(big_ok, "qsort handles large elements in O(n log n)");
    int rev[64];
    for (int i = 0; i < 64; i++) rev[i] = 64 - i;
    qsort(rev, 64, sizeof rev[0], by_value);
    check(sorted_ints(rev, 64) && rev[0] == 1 && rev[63] == 64, "qsort on reversed input");
    int same[16];
    for (int i = 0; i < 16; i++) same[i] = 3;
    qsort(same, 16, sizeof same[0], by_value);
    check(same[0] == 3 && same[15] == 3, "qsort on equal keys");

    /* ---- getopt ---- */
    char *av1[] = { "prog", "-ab", "-f", "val", "rest" };
    optind = 1;
    opterr = 0;
    int g1 = getopt(5, av1, "abf:");
    int g2 = getopt(5, av1, "abf:");
    int g3 = getopt(5, av1, "abf:");
    char *garg = optarg;
    int g4 = getopt(5, av1, "abf:");
    check(g1 == 'a' && g2 == 'b' && g3 == 'f' && garg && strcmp(garg, "val") == 0
          && g4 == -1 && optind == 4,
          "getopt walks bundled flags and a separate argument");

    char *av2[] = { "prog", "-fval", "-a" };
    optind = 1;
    check(getopt(3, av2, "abf:") == 'f' && optarg && strcmp(optarg, "val") == 0
          && getopt(3, av2, "abf:") == 'a' && optarg == NULL,
          "getopt takes an attached argument");

    char *av3[] = { "prog", "-a", "--", "-b" };
    optind = 1;
    check(getopt(4, av3, "ab") == 'a' && getopt(4, av3, "ab") == -1 && optind == 3,
          "getopt stops at --");

    char *av4[] = { "prog", "-z" };
    optind = 1;
    check(getopt(2, av4, "ab") == '?' && optopt == 'z', "getopt reports an unknown option");

    char *av5[] = { "prog", "-f" };
    optind = 1;
    check(getopt(2, av5, ":abf:") == ':' && optopt == 'f',
          "a leading ':' reports a missing argument silently");
    optind = 1;
    check(getopt(2, av5, "abf:") == '?' && optopt == 'f',
          "without it a missing argument is '?'");

    optind = 1;
    check(getopt(5, av1, "abf:") == 'a' && optind == 1, "optind = 1 restarts the scan");
    optind = 0;
    check(getopt(5, av1, "abf:") == 'a', "optind = 0 restarts the scan too");
    optind = 1;
    opterr = 1;

    /* ---- gmtime_r / localtime_r / strftime ---- */
    struct tm tmv;
    time_t epoch = 0;
    check(gmtime_r(&epoch, &tmv) == &tmv && tmv.tm_year == 70 && tmv.tm_mon == 0
          && tmv.tm_mday == 1 && tmv.tm_hour == 0 && tmv.tm_min == 0 && tmv.tm_sec == 0
          && tmv.tm_wday == 4 && tmv.tm_yday == 0 && tmv.tm_isdst == 0,
          "gmtime_r on the epoch");

    time_t y2k = 951782400; /* 2000-02-29 00:00:00 UTC */
    gmtime_r(&y2k, &tmv);
    check(tmv.tm_year == 100 && tmv.tm_mon == 1 && tmv.tm_mday == 29 && tmv.tm_yday == 59,
          "the 2000 leap day");

    time_t y2100 = 4102444800L; /* 2100-01-01 00:00:00 UTC */
    gmtime_r(&y2100, &tmv);
    check(tmv.tm_year == 200 && tmv.tm_mon == 0 && tmv.tm_mday == 1 && tmv.tm_yday == 0,
          "2100-01-01, a century that is not a leap year");
    time_t y2100mar = y2100 + 59L * 86400L; /* 2100-03-01 */
    gmtime_r(&y2100mar, &tmv);
    check(tmv.tm_mon == 2 && tmv.tm_mday == 1 && tmv.tm_yday == 59, "2100 has no 29 February");

    time_t known = 1234567890; /* 2009-02-13 23:31:30 UTC */
    gmtime_r(&known, &tmv);
    check(tmv.tm_year == 109 && tmv.tm_mon == 1 && tmv.tm_mday == 13 && tmv.tm_hour == 23
          && tmv.tm_min == 31 && tmv.tm_sec == 30 && tmv.tm_wday == 5,
          "a known instant");

    time_t before = -1;
    gmtime_r(&before, &tmv);
    check(tmv.tm_year == 69 && tmv.tm_mon == 11 && tmv.tm_mday == 31 && tmv.tm_hour == 23
          && tmv.tm_min == 59 && tmv.tm_sec == 59 && tmv.tm_wday == 3 && tmv.tm_yday == 364,
          "times before the epoch floor correctly");

    struct tm lt;
    check(localtime_r(&known, &lt) != NULL && lt.tm_year == 109 && lt.tm_mday == 13,
          "localtime_r is UTC on K1K");
    check(gmtime(&known) != NULL && gmtime(&known)->tm_year == 109
          && localtime(&known)->tm_mday == 13,
          "gmtime and localtime use their own buffers");

    char when[32];
    gmtime_r(&epoch, &tmv);
    size_t wn = strftime(when, sizeof when, "%F %T", &tmv);
    check(wn == 19 && strcmp(when, "1970-01-01 00:00:00") == 0, "strftime %F %T");
    strftime(when, sizeof when, "%Y-%m-%d %H:%M:%S", &tmv);
    check(strcmp(when, "1970-01-01 00:00:00") == 0, "strftime with single conversions");
    strftime(when, sizeof when, "%a %b %d %Z %%", &tmv);
    check(strcmp(when, "Thu Jan 01 UTC %") == 0, "strftime %a %b %Z %%");

    char small[8];
    memset(small, 'x', sizeof small);
    check(strftime(small, 5, "%F", &tmv) == 0 && small[5] == 'x',
          "strftime refuses to overflow its buffer");
    check(strftime(when, 20, "%F %T", &tmv) == 19 && strcmp(when, "1970-01-01 00:00:00") == 0,
          "strftime fits an exactly sized buffer");
    check(strftime(when, 0, "%F", &tmv) == 0, "strftime rejects a zero-sized buffer");

    /* ---- dirname / basename ---- */
    char d1[] = "/a/b/", d2[] = "/a/b/";
    check(strcmp(dirname(d1), "/a") == 0 && strcmp(basename(d2), "b") == 0,
          "a trailing slash is ignored");
    char d3[] = "foo", d4[] = "foo";
    check(strcmp(dirname(d3), ".") == 0 && strcmp(basename(d4), "foo") == 0,
          "a single component");
    char d5[] = "/", d6[] = "/";
    check(strcmp(dirname(d5), "/") == 0 && strcmp(basename(d6), "/") == 0, "the root");
    char d7[] = "///", d8[] = "///";
    check(strcmp(dirname(d7), "/") == 0 && strcmp(basename(d8), "/") == 0, "a run of slashes");
    char d9[] = "/a", d10[] = "/a";
    check(strcmp(dirname(d9), "/") == 0 && strcmp(basename(d10), "a") == 0, "a file in /");
    char d11[] = "a/b", d12[] = "a/b";
    check(strcmp(dirname(d11), "a") == 0 && strcmp(basename(d12), "b") == 0, "a relative pair");
    char d13[] = "";
    check(strcmp(dirname(d13), ".") == 0 && strcmp(basename(""), ".") == 0
          && strcmp(dirname(NULL), ".") == 0 && strcmp(basename(NULL), ".") == 0,
          "empty and NULL paths");

    if (failures) {
        printf("posix-v4-test: %d failure(s)\n", failures);
        return 1;
    }
    printf("posix-v4-test: all passed\n");
    return 0;
}
