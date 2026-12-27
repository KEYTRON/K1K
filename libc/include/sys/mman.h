#ifndef _K1K_SYS_MMAN_H
#define _K1K_SYS_MMAN_H
#include <stddef.h>

#define PROT_NONE 0
#define PROT_READ 1
#define PROT_WRITE 2
#define PROT_EXEC 4

#define MAP_SHARED 1
#define MAP_PRIVATE 2
#define MAP_ANONYMOUS 0x20
#define MAP_ANON MAP_ANONYMOUS

#define MAP_FAILED ((void *)-1)

/* Only anonymous private mappings exist on K1K: `addr` must be NULL, `fd`
   -1 and `offset` 0. Everything else is EINVAL. */
void *mmap(void *addr, size_t len, int prot, int flags, int fd, long offset);
int munmap(void *addr, size_t len);

#endif
