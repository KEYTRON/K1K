#ifndef _SYS_WAIT_H
#define _SYS_WAIT_H
#include <unistd.h>

/* waitpid() over SYS_WAIT, plus the POSIX status decoding.
   A task that exited with code c >= 0 encodes (c & 0xff) << 8; a task the
   kernel killed encodes the signal in the low seven bits. */
#define WNOHANG 1

#ifndef WIFEXITED
#define WIFEXITED(s) (((s) & 0x7f) == 0)
#define WEXITSTATUS(s) (((s) >> 8) & 0xff)
#define WIFSIGNALED(s) ((((signed char)((((s) & 0x7f) + 1)) >> 1) > 0)
#define WTERMSIG(s) ((s) & 0x7f)
#endif

pid_t waitpid(pid_t pid, int *status, int options);

/* The wait status a K1K exit code maps to (k1k_status_from_code is the
   encoding the runtime applies, exposed here so it can be unit tested). */
int k1k_status_from_code(long code);

#endif
