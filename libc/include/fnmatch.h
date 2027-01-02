#ifndef _FNMATCH_H
#define _FNMATCH_H
/* POSIX v5 fnmatch(): shell-style pattern matching.
 *
 * The pattern may use '*', '?', bracket expressions ([abc], [!a-z], [a-z],
 * [[:alpha:]]) and, unless FNM_NOESCAPE is set, backslash escapes.  The call
 * returns 0 when the string matches and FNM_NOMATCH when it does not. */
#define FNM_NOMATCH 1
/* A slash in the string must be matched by a slash in the pattern: '*', '?'
   and bracket expressions never match one. */
#define FNM_PATHNAME (1 << 0)
/* A backslash in the pattern is an ordinary character, not an escape. */
#define FNM_NOESCAPE (1 << 1)
/* A leading period (at the start of the string, or of a path component when
   FNM_PATHNAME is set) is matched by nothing but a literal period: a bracket
   expression never matches it either. */
#define FNM_PERIOD (1 << 2)
int fnmatch(const char *pattern, const char *string, int flags);
#endif
