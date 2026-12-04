/* Inject one EINTR below the language runtime, only in the explicitly armed
 * fixture child. Forward the retry to the real kernel. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <sys/file.h>
#include <sys/wait.h>

static int pending_lock, pending_wait;
static int locks, waits;

void vms_arm(void) { pending_lock = pending_wait = 1; }
int vms_calls(void) { return locks * 10 + waits; }

int flock(int fd, int op) {
    static int (*real_flock)(int, int);
    if (!real_flock) real_flock = dlsym(RTLD_NEXT, "flock");
    if (op == (LOCK_EX | LOCK_NB)) {
        ++locks;
        if (pending_lock) { pending_lock = 0; errno = EINTR; return -1; }
    }
    return real_flock(fd, op);
}

pid_t waitpid(pid_t pid, int *status, int options) {
    static pid_t (*real_waitpid)(pid_t, int *, int);
    if (!real_waitpid) real_waitpid = dlsym(RTLD_NEXT, "waitpid");
    if (options == WNOHANG) {
        ++waits;
        if (pending_wait) { pending_wait = 0; errno = EINTR; return -1; }
    }
    return real_waitpid(pid, status, options);
}
