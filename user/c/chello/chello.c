/* chello - an ordinary C program running as a K1K service.
 *
 * Nothing here is K1K-specific: it is stdio, stdlib and string.h, linked against
 * the small C library in libc/. Its manifest line (`fs,console`) is all the
 * authority it has: files through the file service and text on the console. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <ctype.h>
#include <errno.h>
#include <sys/stat.h>
#include <sys/mman.h>
#include <unistd.h>
#include <time.h>
#include <sys/time.h>
#include <fcntl.h>
#include <signal.h>
#include <sys/wait.h>
#include <dirent.h>
#include <k1k.h>

static int by_value(const void *a, const void *b) {
    int x = *(const int *)a, y = *(const int *)b;
    return (x > y) - (x < y);
}

int main(int argc, char **argv) {
    printf("chello: a C program in ring 3 (%s)\n", "libc/k1kc");

    int v[] = { 42, 7, 19, -3, 100, 0, 7 };
    qsort(v, sizeof v / sizeof v[0], sizeof v[0], by_value);
    printf("chello: sorted:");
    for (size_t i = 0; i < sizeof v / sizeof v[0]; i++) printf(" %d", v[i]);
    printf("\n");

    char *text = malloc(8);
    strcpy(text, "grow");
    text = realloc(text, 64);
    strcat(text, "ing heap");
    printf("chello: %s, %zu bytes, strtol(\"0x1f\") = %ld\n", text, strlen(text), strtol("0x1f", NULL, 0));
    free(text);

    char line[96];
    snprintf(line, sizeof line, "%-8s|%6.3s|%#06x|%+d", "left", "truncated", 255, 7);
    printf("chello: [%s]\n", line);

    FILE *f = fopen("/README.TXT", "r");
    if (!f) {
        printf("chello: cannot open /README.TXT\n");
        return 1;
    }
    char first[80];
    if (fgets(first, sizeof first, f)) {
        { char *nl = strchr(first, '\n'); if (nl) *nl = '\0'; }
        printf("chello: /README.TXT says \"%s\"\n", first);
    }
    fclose(f);

    /* The writable FAT16 API from C: mkdir/unlink/rename wear their POSIX
       names, creating a file with its content is the K1K-specific
       k1kc_create. Names are pre-cleaned and a directory from a previous
       boot of the same image is fine, like the fatwrite service does. */
    const char *dir = "/CHELLO", *a = "/CHELLO/A.TXT", *b = "/CHELLO/B.TXT";
    unlink(a);
    unlink(b);
    if (mkdir(dir, 0) != 0 && errno != EEXIST) {
        printf("chello: mkdir %s: errno %d\n", dir, errno);
        return 1;
    }
    if (k1kc_create(a, strlen(a), "hello, FAT16", 12, 0) != 0) {
        printf("chello: create %s failed\n", a);
        return 1;
    }
    if (rename(a, b) != 0) {
        printf("chello: rename: errno %d\n", errno);
        return 1;
    }
    f = fopen(b, "r");
    if (!f) {
        printf("chello: cannot reopen %s\n", b);
        return 1;
    }
    char back[16] = { 0 };
    size_t got = fread(back, 1, 12, f);
    fclose(f);
    if (got != 12 || memcmp(back, "hello, FAT16", 12) != 0) {
        printf("chello: read back \"%s\"\n", back);
        return 1;
    }
    if (unlink(b) != 0) {
        printf("chello: unlink: errno %d\n", errno);
        return 1;
    }
    printf("chello: writes: ok\n");

    time_t now = time(NULL);
    unsigned char entropy[4096 + 17] = { 0 };
    int nonzero = 0;
    k1kc_entropy(entropy, sizeof entropy);
    for (size_t i = 0; i < sizeof entropy; i++) {
        if (entropy[i] != 0) nonzero = 1;
    }
    if (now < 1767225600 || !nonzero) {
        printf("chello: rtc/rng: failed (time=%ld)\n", (long)now);
        return 1;
    }
    printf("chello: rtc/rng: ok\n");

    /* The POSIX layer: environment, clocks, stat and descriptors. */
    int env_ok = getenv("OS") && strcmp(getenv("OS"), "K1OS") == 0
              && setenv("K1K_TEST", "one", 1) == 0 && strcmp(getenv("K1K_TEST"), "one") == 0
              && setenv("K1K_TEST", "two", 0) == 0 && strcmp(getenv("K1K_TEST"), "one") == 0
              && setenv("K1K_TEST", "two", 1) == 0 && strcmp(getenv("K1K_TEST"), "two") == 0
              && unsetenv("K1K_TEST") == 0 && getenv("K1K_TEST") == NULL
              && setenv("BAD=NAME", "x", 1) == -1 && errno == EINVAL;
    struct timespec ts_r, ts_m;
    struct timeval tv;
    int clock_ok = clock_gettime(CLOCK_REALTIME, &ts_r) == 0
                && clock_gettime(CLOCK_MONOTONIC, &ts_m) == 0
                && gettimeofday(&tv, NULL) == 0
                && ts_r.tv_sec > 1767225600 && tv.tv_sec == ts_r.tv_sec
                && ts_m.tv_nsec >= 0 && ts_m.tv_nsec < 1000000000;
    struct stat st;
    int stat_ok = stat("/README.TXT", &st) == 0 && S_ISREG(st.st_mode) && st.st_size > 0;
    int fd = open("/README.TXT", O_RDONLY);
    int read_ok = 0;
    if (fd >= 0) {
        char tail[8];
        long end = lseek(fd, 0, SEEK_END);
        long at = lseek(fd, 2, SEEK_SET);
        ssize_t got = read(fd, tail, 4);
        struct stat fst;
        read_ok = end > 2 && at == 2 && got == 4 && fstat(fd, &fst) == 0 && fst.st_size == st.st_size;
        close(fd);
    }
    int write_ok = 0;
    fd = open("/POSIX.TXT", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd >= 0) {
        const char *msg = "posix\n";
        write_ok = write(fd, msg, 6) == 6 && close(fd) == 0;
        int rfd = open("/POSIX.TXT", O_RDONLY);
        if (rfd >= 0) {
            char back[8] = { 0 };
            write_ok = write_ok && read(rfd, back, 6) == 6 && memcmp(back, msg, 6) == 0;
            close(rfd);
        } else {
            write_ok = 0;
        }
        if (unlink("/POSIX.TXT") != 0) write_ok = 0;
    }
    if (env_ok && clock_ok && stat_ok && read_ok && write_ok) {
        printf("chello: posix/env/clock: ok\n");
    } else {
        printf("chello: posix/env/clock: FAILED (env %d clock %d stat %d read %d write %d)\n",
               env_ok, clock_ok, stat_ok, read_ok, write_ok);
        return 1;
    }
    /* Page-backed memory: an anonymous mapping of two pages, then a malloc
       large enough to be served by the same page-backed path. */
    unsigned char *m = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    int map_ok = 0;
    if (m != MAP_FAILED) {
        map_ok = 1;
        for (size_t i = 0; i < 8192; i++) m[i] = (unsigned char)(i * 7u + 1u);
        for (size_t i = 0; i < 8192; i++)
            if (m[i] != (unsigned char)(i * 7u + 1u)) { map_ok = 0; break; }
        if (munmap(m, 8192) != 0) map_ok = 0;
    }
    const size_t big = 64u * 1024u;
    unsigned char *p = malloc(big);
    int big_ok = 0;
    if (p) {
        big_ok = 1;
        for (size_t i = 0; i < big; i++) p[i] = (unsigned char)(i ^ 0x5Au);
        for (size_t i = 0; i < big; i++)
            if (p[i] != (unsigned char)(i ^ 0x5Au)) { big_ok = 0; break; }
        unsigned char *q = realloc(p, 96u * 1024u);
        if (!q) {
            big_ok = 0;
        } else {
            for (size_t i = 0; i < big; i++)
                if (q[i] != (unsigned char)(i ^ 0x5Au)) { big_ok = 0; break; }
            p = q;
        }
        free(p);
    }
    if (map_ok && big_ok) {
        printf("chello: mmap/large-malloc: ok\n");
    } else {
        printf("chello: mmap/large-malloc: FAILED (mmap %d, malloc %d)\n", map_ok, big_ok);
        return 1;
    }

    /* The process id comes from the runtime's task id. */
    pid_t pid = getpid();
    if (pid <= 0) {
        printf("chello: getpid: FAILED (%d)\n", (int)pid);
        return 1;
    }
    printf("chello: getpid: ok\n");

    /* Arguments the spawner passed in the launch args (argv0=/args=). */
    if (argc > 1) {
        printf("chello: argv[1]=%s (argc=%d)\n", argv[1], argc);
        for (int i = 0; i < argc; i++) printf("chello: argv[%d]=%s\n", i, argv[i]);
    }

    /* The POSIX process API. This program holds no 'control' capability, so
       kill is refused with EPERM and nothing is terminated; waitpid on a task
       that never existed fails. Both prove the syscalls are wired. */
    int wstatus = 0;
    errno = 0;
    int waited = waitpid(99999, &wstatus, WNOHANG);
    int wait_err = errno;
    errno = 0;
    int killed = kill(1, SIGTERM);
    int kill_err = errno;
    if (waited == -1 && wait_err != 0 && killed == -1 && kill_err == EPERM) {
        printf("chello: proc-api: ok\n");
    } else {
        printf("chello: proc-api: FAILED (waitpid %d errno %d, kill %d errno %d)\n",
               waited, wait_err, killed, kill_err);
        return 1;
    }

    /* The POSIX v3 layer: the working directory, access(), isatty(), the
       sleep family and directory iteration. */
    char cwdbuf[64];
    int dir_ok = getcwd(cwdbuf, sizeof cwdbuf) != NULL && strcmp(cwdbuf, "/") == 0
              && chdir("/SVC") == 0
              && getcwd(cwdbuf, sizeof cwdbuf) != NULL && strcmp(cwdbuf, "/SVC") == 0
              && access("/README.TXT", F_OK) == 0
              && access("/NO_SUCH_FILE", F_OK) == -1
              && isatty(1) == 1;
    DIR *dp = opendir("/SVC");
    int entries = 0;
    if (dp) {
        while (readdir(dp) != NULL) entries++;
        dir_ok = dir_ok && closedir(dp) == 0 && entries >= 1;
    } else {
        dir_ok = 0;
    }
    dir_ok = dir_ok && chdir("/") == 0 && usleep(1000) == 0;
    if (dir_ok) {
        printf("chello: posix-dir-cwd: ok\n");
    } else {
        printf("chello: posix-dir-cwd: FAILED (entries %d)\n", entries);
        return 1;
    }

    printf("chello: done\n");

    return 0;
}
