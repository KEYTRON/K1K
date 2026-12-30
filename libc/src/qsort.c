/* POSIX v4 sorting and searching.
 *
 * qsort() is an iterative heapsort: O(n log n) in the worst case, no
 * recursion and no allocation, so it is safe on a small ring 3 stack. It
 * handles any element size. */
#include <stdlib.h>
#include <stddef.h>

static void swap_bytes(unsigned char *a, unsigned char *b, size_t size) {
    for (size_t i = 0; i < size; i++) {
        unsigned char t = a[i];
        a[i] = b[i];
        b[i] = t;
    }
}

/* Restore the heap property for the subtree rooted at root, in a[0..n). */
static void sift_down(unsigned char *base, size_t root, size_t n, size_t size,
                      int (*cmp)(const void *, const void *)) {
    while (n >= 2 && root <= (n - 2) / 2) { /* root has at least one child */
        size_t child = root * 2 + 1;
        if (child + 1 < n && cmp(base + child * size, base + (child + 1) * size) < 0)
            child++;
        if (cmp(base + root * size, base + child * size) >= 0) break;
        swap_bytes(base + root * size, base + child * size, size);
        root = child;
    }
}

void qsort(void *base, size_t n, size_t size,
           int (*cmp)(const void *, const void *)) {
    unsigned char *a = base;
    if (!a || size == 0 || n < 2) return;
    for (size_t i = n / 2; i > 0; i--) sift_down(a, i - 1, n, size, cmp);
    for (size_t end = n - 1; end > 0; end--) {
        swap_bytes(a, a + end * size, size);
        sift_down(a, 0, end, size, cmp);
    }
}

void *bsearch(const void *key, const void *base, size_t n, size_t size,
              int (*cmp)(const void *, const void *)) {
    const unsigned char *a = base;
    size_t lo = 0, hi = n;
    if (!a || size == 0) return NULL;
    while (lo < hi) {
        size_t mid = lo + (hi - lo) / 2;
        int c = cmp(key, a + mid * size);
        if (c == 0) return (void *)(a + mid * size);
        if (c < 0) hi = mid;
        else lo = mid + 1;
    }
    return NULL;
}
