/* Anonymous private mappings on kernel memory objects (k1kc_mmap_pages). */
#include <sys/mman.h>
#include <stddef.h>
#include <errno.h>
#include <k1k.h>

#define PAGE 4096u

void *mmap(void *addr, size_t len, int prot, int flags, int fd, long offset) {
    if (addr != NULL || fd != -1 || offset != 0) { errno = EINVAL; return MAP_FAILED; }
    if ((flags & MAP_ANONYMOUS) == 0 || (flags & MAP_PRIVATE) == 0) { errno = EINVAL; return MAP_FAILED; }
    if (prot == PROT_NONE || (prot & ~(PROT_READ | PROT_WRITE)) != 0) { errno = EINVAL; return MAP_FAILED; }
    if (len == 0) { errno = EINVAL; return MAP_FAILED; }
    if (len > (size_t)-1 - (PAGE - 1)) { errno = ENOMEM; return MAP_FAILED; }
    size_t pages = (len + (PAGE - 1)) / PAGE;
    void *p = k1kc_mmap_pages(pages);
    if (p == NULL) { errno = ENOMEM; return MAP_FAILED; }
    return p;
}

int munmap(void *addr, size_t len) {
    if (addr == NULL || len == 0) { errno = EINVAL; return -1; }
    size_t pages = (len + (PAGE - 1)) / PAGE;
    if (k1kc_munmap_pages(addr, pages) != 0) { errno = EINVAL; return -1; }
    return 0;
}
