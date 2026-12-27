#ifndef _SYS_STAT_H
#define _SYS_STAT_H
/* The FAT16 volume has no modes; mkdir takes one for POSIX shape and ignores it. */
typedef unsigned mode_t;
#define S_IFMT 0170000u
#define S_IFDIR 0040000u
#define S_IFREG 0100000u
#define S_ISREG(m) (((m) & S_IFMT) == S_IFREG)
#define S_ISDIR(m) (((m) & S_IFMT) == S_IFDIR)
struct stat {
    unsigned long st_size;
    mode_t st_mode;
};
int mkdir(const char *path, mode_t mode);
int stat(const char *path, struct stat *st);
int fstat(int fd, struct stat *st);
#endif
