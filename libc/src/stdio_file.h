/* The stream object behind FILE.  stdio.c owns the streams themselves; every
 * question about position, pushback and error state is answered here, so the
 * host unit test can compile that half without the file service.
 *
 * The public fseek(), rewind(), ferror(), clearerr() and ungetc() in stdio.c
 * are one-line forwarders to these. */
#ifndef K1K_STDIO_FILE_H
#define K1K_STDIO_FILE_H
#include <stddef.h>

struct K1KFile {
    int kind;                 /* 0 stdin, 1 stdout, 2 stderr, 3 file in memory */
    unsigned char *data;
    size_t len, pos;
    int eof;
    int err;                  /* sticky, cleared by clearerr() and rewind() */
    int ungot;                /* the byte ungetc() pushed back, or -1 */
};

int k1k_stream_seek(struct K1KFile *f, long offset, int whence);
void k1k_stream_rewind(struct K1KFile *f);
int k1k_stream_ungetc(int c, struct K1KFile *f);
int k1k_stream_pop(struct K1KFile *f, int *out);
int k1k_stream_ferror(struct K1KFile *f);
void k1k_stream_clearerr(struct K1KFile *f);

#endif
