/* Parsing of the launch arguments a K1K spawner attaches to a task.
 *
 * The Rust entry point in user/libc-sys applies the same rules to
 * k1k_rt::args() before it calls main(argc, argv): the argv0= (or name=)
 * line names argv[0], args= carries the user arguments, and every
 * env=NAME=VALUE line is handed to setenv(). Lines the kernel cares about
 * (caps=, oneshot=1, k1fs=1) are ignored here.
 *
 * Header-only and free of any K1K dependency, so the host unit test in
 * libc/tests/argv-test.c can exercise it.
 */
#ifndef K1K_ARGV_PARSE_H
#define K1K_ARGV_PARSE_H

#include <stddef.h>
#include <string.h>

/* Most entries argv can hold, argv[0] included. */
#define K1K_ARGV_MAX 32
/* Most env= lines one launch can carry. */
#define K1K_ENV_MAX 32
#define K1K_NAME_MAX 64
#define K1K_VALUE_MAX 128
#define K1K_ARGS_MAX 512

struct k1k_launch {
    char argv0[K1K_NAME_MAX]; /* argv[0]; "program" when the launch named none */
    char args[K1K_ARGS_MAX];  /* the text of the args= line, "" when absent */
    int has_args;             /* whether an args= line was present at all */
    char env_name[K1K_ENV_MAX][K1K_NAME_MAX];
    char env_value[K1K_ENV_MAX][K1K_VALUE_MAX];
    int env_count;
};

/* Copy at most cap-1 bytes of src[0..n) into dst and terminate it. */
static void k1k_copy(char *dst, size_t cap, const char *src, size_t n) {
    if (cap == 0) return;
    if (n > cap - 1) n = cap - 1;
    memcpy(dst, src, n);
    dst[n] = '\0';
}

/* Drop leading and trailing blanks, in place. */
static void k1k_trim(char *s) {
    size_t lead = 0, n = strlen(s);
    while (n > 0 && (s[n - 1] == ' ' || s[n - 1] == '\t' || s[n - 1] == '\r')) s[--n] = '\0';
    while (s[lead] == ' ' || s[lead] == '\t') lead++;
    if (lead > 0) memmove(s, s + lead, n - lead + 1);
}

/* Split text into whitespace-separated tokens ("..." keeps its spaces and
 * forms a token of its own), writing each token NUL-terminated into buf
 * (buf_len bytes) and its offset into starts. Returns how many tokens were
 * stored, at most max; anything beyond that is dropped, and a token that does
 * not fit in buf ends the split. */
static int k1k_split_args(const char *text, char *buf, size_t buf_len,
                          size_t *starts, int max) {
    int count = 0, in_token = 0, quoted = 0;
    size_t len = 0, start = 0;
    if (!text || !buf || !starts || buf_len == 0 || max <= 0) return 0;
    for (const char *p = text;; p++) {
        char c = *p;
        int space = !quoted && (c == ' ' || c == '\t' || c == '\r' || c == '\n');
        if (c == '"') {
            if (!in_token) { in_token = 1; start = len; }
            quoted = !quoted;
            continue;
        }
        if (c == '\0' || space) {
            if (in_token) {
                if (len >= buf_len) return count; /* no room for the terminator */
                buf[len++] = '\0';
                if (count < max) starts[count++] = start;
                in_token = 0;
            }
            if (c == '\0') break;
            continue;
        }
        if (!in_token) { in_token = 1; start = len; }
        if (len + 1 >= buf_len) return count; /* keep one byte for the NUL */
        buf[len++] = c;
    }
    return count;
}

/* Read the launch arguments (key=value lines) into out. */
static void k1k_parse_launch(const char *text, struct k1k_launch *out) {
    const char *line;
    int have_argv0 = 0;
    memset(out, 0, sizeof *out);
    k1k_copy(out->argv0, sizeof out->argv0, "program", 7);
    if (!text) return;
    for (line = text; *line;) {
        const char *nl = strchr(line, '\n');
        size_t n = nl ? (size_t)(nl - line) : strlen(line);
        const char *eq = memchr(line, '=', n);
        if (eq) {
            size_t klen = (size_t)(eq - line);
            const char *val = eq + 1;
            size_t vlen = n - klen - 1;
            if (klen == 5 && memcmp(line, "argv0", 5) == 0) {
                k1k_copy(out->argv0, sizeof out->argv0, val, vlen);
                k1k_trim(out->argv0);
                have_argv0 = 1;
            } else if (klen == 4 && memcmp(line, "name", 4) == 0) {
                if (!have_argv0) {
                    k1k_copy(out->argv0, sizeof out->argv0, val, vlen);
                    k1k_trim(out->argv0);
                }
            } else if (klen == 4 && memcmp(line, "args", 4) == 0) {
                k1k_copy(out->args, sizeof out->args, val, vlen);
                k1k_trim(out->args);
                out->has_args = 1;
            } else if (klen == 3 && memcmp(line, "env", 3) == 0) {
                const char *eq2 = memchr(val, '=', vlen);
                if (eq2 && out->env_count < K1K_ENV_MAX) {
                    int i = out->env_count++;
                    size_t nlen = (size_t)(eq2 - val);
                    k1k_copy(out->env_name[i], sizeof out->env_name[i], val, nlen);
                    k1k_trim(out->env_name[i]);
                    k1k_copy(out->env_value[i], sizeof out->env_value[i], eq2 + 1, vlen - nlen - 1);
                    k1k_trim(out->env_value[i]);
                }
            }
        }
        if (!nl) break;
        line = nl + 1;
    }
}

#endif
