#ifndef _SIGNAL_H
#define _SIGNAL_H
#include <unistd.h>

#ifndef SIGINT
#define SIGINT 2
#endif
#ifndef SIGKILL
#define SIGKILL 9
#endif
#ifndef SIGTERM
#define SIGTERM 15
#endif

/* kill() over SYS_KILL: needs the 'control' capability, EPERM without it. */
int kill(pid_t pid, int sig);

#endif
