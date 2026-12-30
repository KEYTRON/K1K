#ifndef _UNISTD_H
#define _UNISTD_H
#include <stddef.h>
typedef long ssize_t;
typedef int pid_t;
typedef unsigned int useconds_t;
#define SEEK_SET 0
#define SEEK_CUR 1
#define SEEK_END 2
/* access() modes: existence, then read, write and execute permission. */
#define F_OK 0
#define X_OK 1
#define W_OK 2
#define R_OK 4
/* A descriptor that is not a terminal reports this; errno.h has no ENOTTY. */
#ifndef ENOTTY
#define ENOTTY 25
#endif
ssize_t read(int fd, void *buf, size_t n);
ssize_t write(int fd, const void *buf, size_t n);
long lseek(int fd, long off, int whence);
int close(int fd);
pid_t getpid(void);
int unlink(const char *path);
int rmdir(const char *path);
/* POSIX v3: working directory, permission probes and sleeping. */
char *getcwd(char *buf, size_t size);
int chdir(const char *path);
int access(const char *path, int mode);
int isatty(int fd);
unsigned int sleep(unsigned int seconds);
int usleep(useconds_t usec);
/* POSIX v4: option parsing. Reset by assigning optind = 1 (or 0). */
extern char *optarg;
extern int optind;
extern int opterr;
extern int optopt;
int getopt(int argc, char *const argv[], const char *optstring);
#endif
