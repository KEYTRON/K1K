/* Stream position, pushback and error state.
 *
 * The file service hands a file over whole, so a stream is a window onto
 * memory: seeking is arithmetic on pos, the end-of-file flag is a comparison,
 * and one byte of pushback is all ungetc() promises.  Split out of stdio.c so
 * the host unit test in libc/tests/posix-v5-test.c can exercise it. */
#include <stdio.h>
#include <errno.h>
#include <stddef.h>
#include "stdio_file.h"

int k1k_stream_seek(struct K1KFile *f, long offset, int whence)
{
    long base, pos;
    if (!f) {
        errno = EINVAL;
        return -1;
    }
    if (f->kind != 3) {
        errno = ESPIPE;   /* the terminal is not seekable */
        return -1;
    }
    switch (whence) {
    case SEEK_SET: base = 0; break;
    case SEEK_CUR: base = (long)f->pos; break;
    case SEEK_END: base = (long)f->len; break;
    default:
        errno = EINVAL;
        return -1;
    }
    pos = base + offset;
    if (pos < 0 || (size_t)pos > f->len) {
        errno = EINVAL;
        return -1;
    }
    f->pos = (size_t)pos;
    f->eof = 0;
    f->ungot = -1;
    return 0;
}

void k1k_stream_rewind(struct K1KFile *f)
{
    if (!f) return;
    f->pos = 0;
    f->eof = 0;
    f->err = 0;
    f->ungot = -1;
}

int k1k_stream_ungetc(int c, struct K1KFile *f)
{
    if (!f || f->kind == 1 || f->kind == 2) return EOF;   /* nothing to push back into */
    if (c == EOF) return EOF;
    if (f->ungot >= 0) return EOF;   /* one byte of pushback is all that is promised */
    f->ungot = (unsigned char)c;
    f->eof = 0;
    return (unsigned char)c;
}

/* Hand the pushed-back byte to the next read: 1 when there was one. */
int k1k_stream_pop(struct K1KFile *f, int *out)
{
    if (!f || f->ungot < 0) return 0;
    *out = f->ungot;
    f->ungot = -1;
    return 1;
}

int k1k_stream_ferror(struct K1KFile *f)
{
    return f ? f->err : 0;
}

void k1k_stream_clearerr(struct K1KFile *f)
{
    if (!f) return;
    f->eof = 0;
    f->err = 0;
}
