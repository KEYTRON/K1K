#ifndef _LIBGEN_H
#define _LIBGEN_H
/* Path helpers (POSIX v4). Both may modify the string they are given and
   return a pointer into it or a static string. */
char *dirname(char *path);
char *basename(char *path);
#endif
