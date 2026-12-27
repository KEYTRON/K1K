#include <stdlib.h>
#include <string.h>
#include <errno.h>

/* The environment of a K1K C program: a small table of name/value strings,
   seeded lazily with the defaults a service can rely on. Nothing here touches
   K1K, so the same code runs in the host unit tests. */

struct env_entry {
    char *name;
    char *value;
};

static struct env_entry *env_tab;
static size_t env_len, env_cap;
static int env_seeded;

static int env_find(const char *name) {
    for (size_t i = 0; i < env_len; i++)
        if (strcmp(env_tab[i].name, name) == 0) return (int)i;
    return -1;
}

static int env_put(const char *name, const char *value) {
    int i = env_find(name);
    size_t vl = strlen(value) + 1;
    if (i >= 0) {
        char *v = malloc(vl);
        if (!v) { errno = ENOMEM; return -1; }
        free(env_tab[i].value);
        memcpy(v, value, vl);
        env_tab[i].value = v;
        return 0;
    }
    if (env_len == env_cap) {
        size_t ncap = env_cap ? env_cap * 2 : 8;
        struct env_entry *t = realloc(env_tab, ncap * sizeof *t);
        if (!t) { errno = ENOMEM; return -1; }
        env_tab = t;
        env_cap = ncap;
    }
    size_t nl = strlen(name) + 1;
    char *n = malloc(nl), *v = malloc(vl);
    if (!n || !v) { free(n); free(v); errno = ENOMEM; return -1; }
    memcpy(n, name, nl);
    memcpy(v, value, vl);
    env_tab[env_len].name = n;
    env_tab[env_len].value = v;
    env_len++;
    return 0;
}

static void env_seed(void) {
    if (env_seeded) return;
    env_seeded = 1;
    env_put("PATH", "/SVC");
    env_put("OS", "K1OS");
    env_put("HOME", "/k1fs");
}

static int env_bad(const char *name) {
    if (!name || !*name || strchr(name, '=')) { errno = EINVAL; return 1; }
    return 0;
}

char *getenv(const char *name) {
    if (env_bad(name)) return NULL;
    env_seed();
    int i = env_find(name);
    return i >= 0 ? env_tab[i].value : NULL;
}

int setenv(const char *name, const char *value, int overwrite) {
    if (env_bad(name) || !value) { errno = EINVAL; return -1; }
    env_seed();
    if (env_find(name) >= 0 && !overwrite) return 0;
    return env_put(name, value);
}

int unsetenv(const char *name) {
    if (env_bad(name)) return -1;
    env_seed();
    int i = env_find(name);
    if (i < 0) return 0;
    free(env_tab[i].name);
    free(env_tab[i].value);
    env_tab[i] = env_tab[--env_len];
    return 0;
}
