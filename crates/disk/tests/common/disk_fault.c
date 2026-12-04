/* Isolated child test, select one file operation with an environment variable. */
#define _GNU_SOURCE
#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

static int fail_step(const char *what) {
    const char *fault = getenv("DISK_COPY_FAULT");
    if (!fault) return 0;
    int fd = open(getenv("DISK_COPY_TRACE"), O_CREAT|O_APPEND|O_WRONLY, 0600);
    if (fd >= 0) { write(fd, what, strlen(what)); write(fd, "\n", 1); close(fd); }
    if (strcmp(fault, what)) return 0;
    errno = EIO;
    return 1;
}
int fsync(int fd) {
    struct stat st;
    if (fstat(fd, &st) == 0 && fail_step(S_ISDIR(st.st_mode) ? "directory" : "file")) return -1;
    return syscall(SYS_fsync, fd);
}
int rename(const char *from, const char *to) {
    if (fail_step("rename")) return -1;
    return syscall(SYS_renameat, AT_FDCWD, from, AT_FDCWD, to);
}
static int scanning(DIR *dir) {
    const char *target = getenv("DISK_SCAN_FAULT");
    if (!target) return 0;
    char proc[64], path[4096];
    snprintf(proc, sizeof(proc), "/proc/self/fd/%d", dirfd(dir));
    ssize_t n = readlink(proc, path, sizeof(path)-1);
    if(n < 0) return 0;
    path[n] = 0;
    return !strcmp(path,target);
}
#define SCAN(fn, type) struct type *fn(DIR *dir) { \
    static struct type *(*real)(DIR *); static DIR *partial; \
    if(!real) real = dlsym(RTLD_NEXT, #fn); \
    if(scanning(dir) && partial == dir) { partial=NULL; errno=EIO; return NULL; } \
    struct type *entry = real(dir); \
    if(entry && scanning(dir) && strcmp(entry->d_name,".") && strcmp(entry->d_name,"..")) partial=dir; \
    return entry; }
SCAN(readdir,dirent)
SCAN(readdir64,dirent64)

#include <stdio.h>
int close(int fd) {
    const char *match = getenv("TEST_CLOSE_FAULT_PATH");
    int inject = 0;
    if (match && fd >= 0) {
        char proc[64], path[4096];
        snprintf(proc, sizeof(proc), "/proc/self/fd/%d", fd);
        ssize_t len = readlink(proc, path, sizeof(path)-1);
        if (len > 0) {
            path[len] = 0;
            inject = !strcmp(path, match) ||
                (!strcmp(match, ".partial") && len >= 8 && !strcmp(path + len - 8, ".partial"));
        }
    }
    int result = syscall(SYS_close, fd);
    if (result == 0 && inject) { errno = EIO; return -1; }
    return result;
}

int posix_fadvise(int fd, off_t off, off_t len, int advice) {
    const char *trace = getenv("DISK_CACHE_ADVICE");
    if (trace && !off && !len && advice == POSIX_FADV_DONTNEED) {
        int out = open(trace, O_CREAT|O_APPEND|O_WRONLY, 0600);
        if (out >= 0) { write(out, "x", 1); close(out); }
    }
    return syscall(SYS_fadvise64, fd, off, len, advice) < 0 ? errno : 0;
}
ssize_t pread64(int fd, void *buf, size_t n, off64_t off) {
    if (getenv("DISK_SHORT_SUPERBLOCK") && off == 1024 && n == 1024) n = 1;
    return syscall(SYS_pread64, fd, buf, n, off);
}

#include <pthread.h>
int pthread_create(pthread_t *thread, const pthread_attr_t *attrs,
                   void *(*entry)(void *), void *arg) {
    if (getenv("DISK_THREAD_FAULT")) return EAGAIN;
    int (*create)(pthread_t *, const pthread_attr_t *, void *(*)(void *), void *) =
        dlsym(RTLD_NEXT, "pthread_create");
    return create(thread, attrs, entry, arg);
}

int mkdir(const char *path, mode_t mode) {
    if (getenv("DISK_MKDIR_DOT") && !strcmp(path,".")) { errno=ENOENT; return -1; }
    return syscall(SYS_mkdirat, AT_FDCWD, path, mode);
}
