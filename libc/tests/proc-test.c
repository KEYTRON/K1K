/* Host unit test for the POSIX process API in libc/src/proc.c: the wait
 * status encoding and decoding, waitpid()/kill() error mapping and the
 * argv/envp serialization posix_spawn() hands to the kernel.
 *
 *   cc -O1 -Wall -Wextra -idirafter libc/include -o build/libc/proc-test libc/tests/proc-test.c
 */
#include <stdio.h>
#include <string.h>
#include <errno.h>
#include <stdint.h>
#include <stddef.h>

#include "../src/proc.c"

static int failures;

static void check(int ok, const char *what) {
    printf("%s %s\n", ok ? "ok  " : "FAIL", what);
    if (!ok) failures++;
}

/* What the fake k1kc_* calls below report. */
static int fake_running;      /* the task is still running */
static long fake_exit_code;   /* its exit code once it is not */
static int fake_kill_result;  /* what k1kc_kill returns */
static int fake_kill_sig;
static char fake_blob[K1K_SPAWN_ARGS_MAX];
static int fake_spawn_result;

int k1kc_wait(int pid, int nohang, int64_t *out_code) {
    if (pid <= 0) return -2;
    if (pid == 99999) return -1;   /* no such task */
    if (fake_running && nohang) return 0;
    *out_code = fake_exit_code;
    return pid;
}

int k1kc_kill(int pid, int code) {
    (void)pid;
    fake_kill_sig = code;
    return fake_kill_result;
}

int k1kc_spawn_elf(const char *path, size_t path_len, const char *args, size_t args_len) {
    (void)path;
    (void)path_len;
    if (args_len >= sizeof fake_blob) return -3;
    memcpy(fake_blob, args, args_len);
    fake_blob[args_len] = '\0';
    return fake_spawn_result;
}

int main(void) {
    int status = 0;
    pid_t pid = 0;

    /* Status encoding: an ordinary exit, and a task the kernel killed. */
    check(k1k_status_from_code(0) == 0, "exit code 0 encodes status 0");
    check(k1k_status_from_code(7) == (7 << 8), "exit code 7 encodes 7 << 8");
    status = k1k_status_from_code(42);
    check(WIFEXITED(status) && !WIFSIGNALED(status), "an exited task is WIFEXITED");
    check(WEXITSTATUS(status) == 42, "WEXITSTATUS returns the exit code");
    status = k1k_status_from_code(256 + 3);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 3, "only the low byte of a code counts");
    status = k1k_status_from_code(-9);
    check(!WIFEXITED(status) && WIFSIGNALED(status), "a killed task is WIFSIGNALED");
    check(WTERMSIG(status) == 9, "WTERMSIG returns the signal");
    status = k1k_status_from_code(-15);
    check(WIFSIGNALED(status) && WTERMSIG(status) == 15, "SIGTERM is reported as 15");

    /* waitpid: an exited task, a running one with WNOHANG, and a missing one. */
    fake_running = 0;
    fake_exit_code = 3;
    check(waitpid(11, &status, 0) == 11, "waitpid returns the pid of the exited task");
    check(WIFEXITED(status) && WEXITSTATUS(status) == 3, "waitpid reports the exit code");
    fake_running = 1;
    check(waitpid(11, &status, WNOHANG) == 0, "WNOHANG returns 0 while the task runs");
    fake_exit_code = -9;
    fake_running = 0;
    check(waitpid(11, &status, 0) == 11 && WIFSIGNALED(status) && WTERMSIG(status) == 9,
          "a killed task is reported as signalled");
    check(waitpid(0, &status, 0) == -1 && errno == ECHILD, "pid 0 has no children to wait for");
    check(waitpid(-1, &status, WNOHANG) == -1 && errno == ECHILD, "pid -1 is not supported");
    errno = 0;
    check(waitpid(99999, &status, WNOHANG) == -1, "an unknown task fails");

    /* kill: success, no such task, and no control capability. */
    fake_kill_result = 0;
    check(kill(5, SIGTERM) == 0 && fake_kill_sig == 15, "kill passes the signal through");
    fake_kill_result = -2;
    check(kill(5, SIGKILL) == -1 && errno == ESRCH, "kill on a missing task is ESRCH");
    fake_kill_result = -1;
    check(kill(5, SIGINT) == -1 && errno == EPERM, "kill without control is EPERM");

    /* The launch arguments posix_spawn builds. */
    {
        char *argv[] = { "prog", "one", "two three", NULL };
        char *envp[] = { "PATH=/SVC", "OS=K1OS", "not-an-assignment", NULL };
        char blob[K1K_SPAWN_ARGS_MAX];
        int n = k1k_spawn_args_build(blob, sizeof blob, argv, envp);
        check(n > 0, "the argument blob is built");
        check(strcmp(blob, "args=one \"two three\"\nenv=PATH=/SVC\nenv=OS=K1OS\n") == 0,
              "argv and envp are serialized into args= and env= lines");
        check(k1k_spawn_args_build(blob, 8, argv, envp) == -1, "a blob that does not fit is refused");
        {
            char *none[] = { "prog", NULL };
            check(k1k_spawn_args_build(blob, sizeof blob, none, NULL) == 0,
                  "a program without arguments or environment builds an empty blob");
        }
    }

    /* posix_spawn: the pid comes back, or an errno. */
    {
        char *argv[] = { "prog", "a", NULL };
        char *envp[] = { "OS=K1OS", NULL };
        fake_spawn_result = 4242;
        check(posix_spawn(&pid, "/SVC/CHELLO.ELF", NULL, NULL, argv, envp) == 0 && pid == 4242,
              "posix_spawn returns the new pid");
        check(strstr(fake_blob, "args=a\n") && strstr(fake_blob, "env=OS=K1OS\n"),
              "posix_spawn hands the blob to the kernel");
        fake_spawn_result = -1;
        check(posix_spawn(&pid, "/SVC/CHELLO.ELF", NULL, NULL, argv, envp) == EPERM,
              "posix_spawn without control is EPERM");
        fake_spawn_result = -2;
        check(posix_spawn(&pid, "/SVC/NOPE.ELF", NULL, NULL, argv, envp) == ENOENT,
              "posix_spawn on a missing image is ENOENT");
        check(posix_spawn(&pid, "", NULL, NULL, argv, envp) == EINVAL, "an empty path is EINVAL");
    }

    if (failures) {
        printf("proc-test: %d failure(s)\n", failures);
        return 1;
    }
    printf("proc-test: all passed\n");
    return 0;
}
