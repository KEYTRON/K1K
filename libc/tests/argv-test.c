/* Host unit test for the launch-argument parser in libc/src/argv_parse.h:
 * the rules the Rust entry point (user/libc-sys) applies to k1k_rt::args()
 * before it calls main(argc, argv).
 *
 *   cc -O1 -Wall -Wextra -idirafter libc/include -o argv-test libc/tests/argv-test.c
 */
#include <stdio.h>
#include <string.h>

#include "../src/argv_parse.h"

#define BUF_LEN 1024

static int failures;

static void check(int ok, const char *what) {
    printf("%s %s\n", ok ? "ok  " : "FAIL", what);
    if (!ok) failures++;
}

static char buf[BUF_LEN];
static size_t starts[K1K_ARGV_MAX + 1];
static struct k1k_launch launch;

/* Build argv out of a launch-argument blob the way k1k_main does; returns argc. */
static int build_argv(const char *text) {
    size_t len;
    int argc, i;
    k1k_parse_launch(text, &launch);
    len = strlen(launch.argv0);
    memcpy(buf, launch.argv0, len + 1);
    starts[0] = 0;
    argc = 1 + k1k_split_args(launch.has_args ? launch.args : "",
                             buf + len + 1, BUF_LEN - len - 1,
                             starts + 1, K1K_ARGV_MAX - 1);
    for (i = 1; i < argc; i++) starts[i] += len + 1;
    return argc;
}

static const char *arg(int i) { return buf + starts[i]; }

static int arg_is(int i, const char *want) { return strcmp(arg(i), want) == 0; }

int main(void) {
    int argc, i;

    /* argv0= names argv[0]; args= carries the user arguments. */
    argc = build_argv("argv0=/SVC/CHELLO.ELF\nargs=foo bar\ncaps=fs=0\noneshot=1");
    check(argc == 3, "argv0= plus two arguments give argc 3");
    check(arg_is(0, "/SVC/CHELLO.ELF"), "argv[0] comes from the argv0= line");
    check(arg_is(1, "foo") && arg_is(2, "bar"), "argv[1..] come from the args= line");

    /* A quoted token keeps its spaces and counts as one argument. */
    argc = build_argv("name=chello\nargs=foo bar \"baz qux\"");
    check(argc == 4, "a quoted token is one argument");
    check(arg_is(3, "baz qux"), "a quoted token keeps its spaces");

    /* name= is the fallback when there is no argv0= line. */
    argc = build_argv("name=chello\noneshot=1");
    check(argc == 1 && arg_is(0, "chello"), "name= names argv[0] when argv0= is absent");

    /* argv0= wins over name=. */
    argc = build_argv("name=chello\nargv0=/SVC/CHELLO.ELF");
    check(argc == 1 && arg_is(0, "/SVC/CHELLO.ELF"), "argv0= wins over name=");

    /* Nothing named: the default program name. */
    argc = build_argv("caps=fs=0\noneshot=1");
    check(argc == 1 && arg_is(0, "program"), "an unnamed launch gives argv[0]=program");

    /* An empty args= line adds nothing, and so does no args= line at all. */
    argc = build_argv("argv0=prog\nargs=");
    check(argc == 1 && launch.has_args == 1, "an empty args= line adds no argument");
    argc = build_argv("argv0=prog");
    check(argc == 1 && launch.has_args == 0, "no args= line adds no argument");

    /* Repeated blanks do not make empty arguments. */
    argc = build_argv("argv0=prog\nargs=   a    b  ");
    check(argc == 3 && arg_is(1, "a") && arg_is(2, "b"), "runs of blanks separate tokens");

    /* The bound on argv. */
    {
        char many[512];
        int n = 0;
        strcpy(many, "argv0=prog\nargs=");
        n = (int)strlen(many);
        for (i = 0; i < 40; i++) {
            many[n++] = 'a' + (char)(i % 26);
            many[n++] = ' ';
        }
        many[n] = '\0';
        argc = build_argv(many);
        check(argc == K1K_ARGV_MAX, "argv stops at K1K_ARGV_MAX entries");
    }

    /* env= lines: name and value, an empty value, and several of them. */
    build_argv("argv0=prog\nenv=FOO=BAR\nenv=EMPTY=\nenv=PATH=/SVC:/k1fs\noneshot=1");
    check(launch.env_count == 3, "every env= line is kept");
    check(strcmp(launch.env_name[0], "FOO") == 0 && strcmp(launch.env_value[0], "BAR") == 0,
          "env=NAME=VALUE splits at the first '='");
    check(strcmp(launch.env_name[1], "EMPTY") == 0 && launch.env_value[1][0] == '\0',
          "env=NAME= keeps an empty value");
    check(strcmp(launch.env_value[2], "/SVC:/k1fs") == 0, "an env value may contain '=' and ':'");

    /* The kernel's own lines are not arguments and not environment. */
    argc = build_argv("caps=fs=0,k1fs=1\noneshot=1\nk1fs=1");
    check(launch.env_count == 0 && launch.has_args == 0 && argc == 1,
          "caps=/oneshot=/k1fs= lines are ignored");

    printf("%s (%d failure%s)\n",
           failures ? "argv-test: FAILED" : "argv-test: all passed",
           failures, failures == 1 ? "" : "s");
    return failures ? 1 : 0;
}
