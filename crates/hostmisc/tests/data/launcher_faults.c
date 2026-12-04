/* Loaded into the launcher (LD_PRELOAD) by its tests: report the cgroup write and the exec
   to the test over a socket and wait for its go-ahead, and fail the parent-death fence. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <unistd.h>

static int fd_matches(int fd, const char *wanted) {
    if (!wanted) return 0;
    char link[64], path[4096];
    snprintf(link, sizeof(link), "/proc/self/fd/%d", fd);
    ssize_t n = readlink(link, path, sizeof(path) - 1);
    if (n < 0) return 0;
    path[n] = 0;
    return !strcmp(path, wanted);
}

static void observe_gate(char stage) {
    const char *out = getenv("HOSTMISC_GATE_OUT"), *in = getenv("HOSTMISC_GATE_IN");
    if (!out || !in) return;
    ssize_t (*next)(int, const void *, size_t) = dlsym(RTLD_NEXT, "write");
    char ack;
    if (next(atoi(out), &stage, 1) != 1 || read(atoi(in), &ack, 1) != 1) _exit(93);
}

ssize_t write(int fd, const void *data, size_t count) {
    if (fd_matches(fd, getenv("HOSTMISC_CGROUP_WRITE"))) observe_gate('g');
    ssize_t (*next)(int, const void *, size_t) = dlsym(RTLD_NEXT, "write");
    return next(fd, data, count);
}

int execvp(const char *program, char *const argv[]) {
    if (!strcmp(program, "/bin/true")) observe_gate('e');
    int (*next)(const char *, char *const[]) = dlsym(RTLD_NEXT, "execvp");
    return next(program, argv);
}

/* HOSTMISC_PRCTL_FAIL=arm fails arming the parent-death signal, =clear clearing it. */
int prctl(int option, ...) {
    va_list ap;
    va_start(ap, option);
    unsigned long a2 = va_arg(ap, unsigned long), a3 = va_arg(ap, unsigned long);
    unsigned long a4 = va_arg(ap, unsigned long), a5 = va_arg(ap, unsigned long);
    va_end(ap);
    const char *fail = getenv("HOSTMISC_PRCTL_FAIL");
    if (fail && option == PR_SET_PDEATHSIG
        && ((a2 == SIGKILL && !strcmp(fail, "arm")) || (a2 == 0 && !strcmp(fail, "clear")))) {
        errno = EPERM;
        return -1;
    }
    int (*next)(int, ...) = dlsym(RTLD_NEXT, "prctl");
    return next(option, a2, a3, a4, a5);
}
