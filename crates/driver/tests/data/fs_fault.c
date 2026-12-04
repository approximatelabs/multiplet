/* One close fault on a test-owned descriptor, inside an isolated test child. */
#define _GNU_SOURCE
#include <unistd.h>
#include <sys/syscall.h>
#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <stdio.h>
#include <limits.h>

static int faulted;

int close(int fd) {
    const char *target = getenv("DRIVER_FAULT_CLOSE");
    if (target && !faulted) {
        char proc[64], path[PATH_MAX];
        snprintf(proc, sizeof(proc), "/proc/self/fd/%d", fd);
        ssize_t len = readlink(proc, path, sizeof(path));
        if (len >= 0 && (size_t)len == strlen(target) && !memcmp(path, target, len)) {
            faulted = 1;
            errno = EIO;
            return -1;
        }
    }
    return syscall(SYS_close, fd);
}

ssize_t getrandom(void *buffer, size_t length, unsigned flags) {
    if (getenv("DRIVER_TEST_ENTROPY") && length > 0) {
        static int interrupted;
        if (!interrupted++) { errno = EINTR; return -1; }
        size_t count = length > 19 ? 19 : length;
        memset(buffer, 0x55, count);
        return count;
    }
    return syscall(SYS_getrandom, buffer, length, flags);
}

#include <stdarg.h>
#include <sys/prctl.h>
static int on_path(int fd, const char *name) {
    const char *target = getenv(name);
    if (!target) return 0;
    char proc[64], path[PATH_MAX];
    snprintf(proc, sizeof(proc), "/proc/self/fd/%d", fd);
    ssize_t size = readlink(proc, path, sizeof(path)-1);
    if (size < 0) return 0;
    path[size] = 0;
    return strcmp(path, target) == 0;
}
int fsync(int fd) {
    if (on_path(fd, "DRIVER_FAULT_FSYNC")) { errno = EIO; return -1; }
    return syscall(SYS_fsync, fd);
}
int prctl(int option, ...) {
    va_list ap;
    va_start(ap, option);
    unsigned long a = va_arg(ap, unsigned long), b = va_arg(ap, unsigned long);
    unsigned long c = va_arg(ap, unsigned long), d = va_arg(ap, unsigned long);
    va_end(ap);
    if (option == PR_SET_PDEATHSIG && a == 0 && getenv("DRIVER_FAULT_CLEAR")) {
        errno = EIO; return -1;
    }
    return syscall(SYS_prctl, option, a,b,c,d);
}
int unlinkat(int fd, const char *name, int flags) {
    if (on_path(fd, "DRIVER_FAULT_UNLINK") && strncmp(name, ".file.", 6) == 0) {
        errno = EACCES; return -1;
    }
    return syscall(SYS_unlinkat, fd, name, flags);
}

#include <fcntl.h>

// Count flush attempts for just the temporary output in this fixture's directory.
ssize_t write(int fd, const void *data, size_t size) {
    const char *prefix = getenv("DRIVER_WRITE_PREFIX");
    if (prefix) {
        char proc[64], path[PATH_MAX];
        snprintf(proc, sizeof(proc), "/proc/self/fd/%d", fd);
        ssize_t n = readlink(proc, path, sizeof(path));
        if (n >= (ssize_t)strlen(prefix) && !memcmp(path, prefix, strlen(prefix))) {
            int log = syscall(SYS_openat, AT_FDCWD, getenv("DRIVER_ATTEMPTS"), O_WRONLY|O_APPEND|O_CREAT, 0600);
            syscall(SYS_write, log, "w", 1);
            syscall(SYS_close, log);
            if (!faulted++) { errno = EIO; return -1; }
        }
    }
    return syscall(SYS_write, fd, data, size);
}
