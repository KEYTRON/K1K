/* POSIX v4 path helpers. Both may modify the string they are given and
 * return a pointer into it or a static string.
 *
 * Only stddef.h and string.h are used, so the host unit test can compile
 * this file directly. */
#include <libgen.h>
#include <stddef.h>
#include <string.h>

static char dot_path[] = ".";
static char root_path[] = "/";

char *dirname(char *path) {
    char *end;

    if (!path || !*path) return dot_path;
    end = path + strlen(path);
    while (end > path && end[-1] == '/') end--; /* trailing slashes */
    if (end == path) { /* nothing but slashes */
        path[0] = '/';
        path[1] = '\0';
        return path;
    }
    while (end > path && end[-1] != '/') end--; /* the last component */
    if (end == path) { /* a single component, no directory part */
        path[0] = '.';
        path[1] = '\0';
        return path;
    }
    while (end > path && end[-1] == '/') end--; /* slashes before it */
    if (end == path) { /* the root directory */
        path[0] = '/';
        path[1] = '\0';
        return path;
    }
    *end = '\0';
    return path;
}

char *basename(char *path) {
    char *end, *start;

    if (!path || !*path) return dot_path;
    end = path + strlen(path);
    while (end > path && end[-1] == '/') end--; /* trailing slashes */
    if (end == path) return root_path;
    start = end;
    while (start > path && start[-1] != '/') start--;
    *end = '\0';
    return start;
}
