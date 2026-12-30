#ifndef _STRINGS_H
#define _STRINGS_H
#include <stddef.h>
/* Case-insensitive comparison (POSIX v4). */
int strcasecmp(const char *s1, const char *s2);
int strncasecmp(const char *s1, const char *s2, size_t n);
#endif
