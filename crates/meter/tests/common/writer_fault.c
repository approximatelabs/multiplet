#define _GNU_SOURCE
#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/stat.h>
#include <unistd.h>
/* Enabled only around append in the child of the writer fault test. */
static int fault(int fd, const char *name) {
    const char *which = getenv("METER_WRITE_FAULT");
    if (fd > 2 && which && !strcmp(which,name)) { errno=EIO; return 1; }
    return 0;
}
ssize_t write(int fd,const void *buf,size_t n) {
    if (fault(fd,"partial_write")) {
        struct stat st;
        if (fstat(fd,&st) < 0 || st.st_size) return -1;
        n = n > 4 ? 4 : n;
    }
    return fault(fd,"write")?-1:syscall(SYS_write,fd,buf,n);}
int ftruncate64(int fd,off64_t n) {return fault(fd,"ftruncate")?-1:syscall(SYS_ftruncate,fd,n);}
int ftruncate(int fd,off_t n) {return ftruncate64(fd,n);}
int fsync(int fd) {return fault(fd,"fsync")?-1:syscall(SYS_fsync,fd);}
int fdatasync(int fd) {return fault(fd,"fdatasync")?-1:syscall(SYS_fdatasync,fd);}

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

ssize_t pread64(int fd, void *buf, size_t n, off64_t off) {
    if (fault(fd,"short_pread") && n > 4) n = 4;
    return syscall(SYS_pread64,fd,buf,n,off);
}
