#ifndef _SPAWN_H
#define _SPAWN_H
#include <stddef.h>
#include <unistd.h>

/* posix_spawn() over SYS_SPAWN_DESC. The file actions and attributes are
   accepted and ignored: a spawned program starts with the capabilities the
   caller delegates, and no descriptor plumbing exists yet. */
typedef struct { int _unused; } posix_spawn_file_actions_t;
typedef struct { int _unused; } posix_spawnattr_t;

/* Most bytes of launch arguments one spawn can carry. */
#define K1K_SPAWN_ARGS_MAX 1024

/* Serialize argv[1..] into an "args=" line and envp[] into "env=NAME=VALUE"
   lines, NUL-terminated in out. Returns the length written, or -1 when the
   blob does not fit in cap bytes. */
int k1k_spawn_args_build(char *out, size_t cap, char *const argv[], char *const envp[]);

/* Returns 0 and stores the new pid in *pid, or an errno value. */
int posix_spawn(pid_t *pid, const char *path,
                const posix_spawn_file_actions_t *file_actions,
                const posix_spawnattr_t *attrp,
                char *const argv[], char *const envp[]);

#endif
