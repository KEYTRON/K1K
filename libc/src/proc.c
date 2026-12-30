/* POSIX process API over the K1K syscalls: waitpid, kill and posix_spawn.
   The three calls that reach the kernel live in user/libc-sys (k1kc_wait,
   k1kc_kill, k1kc_spawn_elf); everything here is plain C on top of them. */
#include <errno.h>
#include <signal.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "../include/spawn.h"
#include "../include/sys/wait.h"
#include <k1k.h>

/* A K1K exit code to a POSIX wait status: a task that returned c >= 0 exited
   with (c & 0xff); a task the kernel killed reports the signal -c. */
int k1k_status_from_code(long code) {
    if (code < 0) return (int)((-code) & 0x7f);
    return (int)((code & 0xff) << 8);
}

pid_t waitpid(pid_t pid, int *status, int options) {
    long code = 0;
    int r;
    /* The kernel waits for one named task; there is no process group or
       "any child" form, so a pid below 1 has no children to report. */
    if (pid < 1) { errno = ECHILD; return -1; }
    r = k1kc_wait(pid, (options & WNOHANG) ? 1 : 0, &code);
    if (r > 0) {
        if (status) *status = k1k_status_from_code(code);
        return (pid_t)r;
    }
    if (r == 0) return 0;          /* WNOHANG and the task is still running */
    errno = (r == -1) ? ECHILD : EINVAL;
    return -1;
}

int kill(pid_t pid, int sig) {
    int r = k1kc_kill(pid, sig);
    if (r == 0) return 0;
    errno = (r == -2) ? ESRCH : EPERM;
    return -1;
}

static int append(char *out, size_t cap, size_t *n, const char *s) {
    size_t len = strlen(s);
    if (*n + len + 1 > cap) return -1;
    memcpy(out + *n, s, len);
    *n += len;
    out[*n] = '\0';
    return 0;
}

int k1k_spawn_args_build(char *out, size_t cap, char *const argv[], char *const envp[]) {
    size_t n = 0;
    int i, quoted;
    if (!out || cap == 0) return -1;
    out[0] = '\0';
    if (argv && argv[1]) {
        if (append(out, cap, &n, "args=") != 0) return -1;
        for (i = 1; argv[i]; i++) {
            quoted = strchr(argv[i], ' ') != NULL;
            if (i > 1 && append(out, cap, &n, " ") != 0) return -1;
            if (quoted && append(out, cap, &n, "\"") != 0) return -1;
            if (append(out, cap, &n, argv[i]) != 0) return -1;
            if (quoted && append(out, cap, &n, "\"") != 0) return -1;
        }
        if (append(out, cap, &n, "\n") != 0) return -1;
    }
    if (envp) {
        for (i = 0; envp[i]; i++) {
            if (!strchr(envp[i], '=')) continue;
            if (append(out, cap, &n, "env=") != 0) return -1;
            if (append(out, cap, &n, envp[i]) != 0) return -1;
            if (append(out, cap, &n, "\n") != 0) return -1;
        }
    }
    return (int)n;
}

int posix_spawn(pid_t *pid, const char *path,
                const posix_spawn_file_actions_t *file_actions,
                const posix_spawnattr_t *attrp,
                char *const argv[], char *const envp[]) {
    char blob[K1K_SPAWN_ARGS_MAX];
    int r;
    (void)file_actions;
    (void)attrp;
    if (!pid || !path || !*path) { errno = EINVAL; return EINVAL; }
    if (k1k_spawn_args_build(blob, sizeof blob, argv, envp) < 0) { errno = ENOMEM; return ENOMEM; }
    r = k1kc_spawn_elf(path, strlen(path), blob, strlen(blob));
    if (r > 0) { *pid = (pid_t)r; return 0; }
    errno = (r == -1) ? EPERM : (r == -2) ? ENOENT : ENOMEM;
    return errno;
}
