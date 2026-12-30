#ifndef _DIRENT_H
#define _DIRENT_H
#include <stddef.h>

#define DT_UNKNOWN 0
#define DT_DIR 4
#define DT_REG 8
#define NAME_MAX 255

struct dirent {
    unsigned long d_ino;
    unsigned char d_type;
    char d_name[256];
};

/* One open directory; the layout belongs to libc/src/dirent.c. */
typedef struct k1k_dir DIR;

DIR *opendir(const char *name);
struct dirent *readdir(DIR *dirp);
void rewinddir(DIR *dirp);
int closedir(DIR *dirp);
#endif
