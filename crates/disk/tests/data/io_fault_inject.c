/* Scoped to the isolated test child. No process or thread limits are changed. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <pthread.h>
#include <unistd.h>
#include <stdio.h>
#include "fault.h"

int pthread_create(pthread_t *t, const pthread_attr_t *attr, void *(*fn)(void *), void *arg) {
    static int started;
    const char *mode = getenv("EXPORTS_REFUSE_THREAD");
    if (mode && (strcmp(mode, "after-one") || started++)) return EAGAIN;
    return ((typeof(&pthread_create))dlsym(RTLD_NEXT, "pthread_create"))(t, attr, fn, arg);
}
ssize_t readlinkat(int fd, const char *name, char *buf, size_t size) {
    if (inject("readlinkat")) return -1;
    if (getenv("EXPORTS_VANISHED_LINK") && !strcmp(name, "vanished")) {
        errno = ENOENT;
        return -1;
    }
    return ((typeof(&readlinkat))dlsym(RTLD_NEXT,"readlinkat"))(fd,name,buf,size);
}

#include <fcntl.h>
#include <stdarg.h>
#include <sys/sendfile.h>
#include <stdio.h>

static int fault(const char *which) {
    const char *selected = getenv("EXPORTS_IO_FAULT");
    return selected && !strcmp(selected, which);
}
#include <sys/syscall.h>

static void record_flags(const char *path, int flags) {
    const char *output = getenv("EXPORTS_STOP_FLAGS");
    size_t len = strlen(path);
    if (!output || len < 5 || strcmp(path + len - 5, "/stop")) return;
    int fd = syscall(SYS_openat, AT_FDCWD, output, O_CREAT|O_WRONLY|O_TRUNC, 0600);
    if (fd >= 0) {
        int mode = flags & (O_CREAT|O_ACCMODE|O_APPEND|O_TRUNC|O_EXCL);
        char text[32];
        int size = snprintf(text,sizeof(text),"%d",mode);
        ssize_t written = write(fd,text,size);
        (void)written;
        close(fd);
    }
}

int open64(const char *path, int flags, ...) {
    mode_t mode = 0;
    if ((flags & O_TMPFILE) == O_TMPFILE || flags & O_CREAT) {
        va_list args;
        va_start(args, flags);
        mode = va_arg(args, int);
        va_end(args);
    }
    if (inject((flags & O_TMPFILE) == O_TMPFILE ? "tmpfile" : "open")) return -1;
    record_flags(path,flags);
    return ((typeof(&open64))dlsym(RTLD_NEXT,"open64"))(path,flags,mode);
}
int open(const char *path, int flags, ...) {
    if (inject((flags & O_TMPFILE) == O_TMPFILE ? "tmpfile" : "open")) return -1;
    record_flags(path,flags);
    mode_t mode = 0;
    if ((flags & O_TMPFILE) == O_TMPFILE || flags & O_CREAT) {
        va_list args;
        va_start(args, flags);
        mode = va_arg(args, int);
        va_end(args);
    }
    if ((flags & O_TMPFILE) == O_TMPFILE && fault("tmpfile")) { errno=EIO; return -1; }
    return ((typeof(&open))dlsym(RTLD_NEXT,"open"))(path,flags,mode);
}
int ftruncate(int fd, off_t size) {
    if (inject("truncate")) return -1;
    if (fault("truncate")) { errno=EIO; return -1; }
    return ((typeof(&ftruncate))dlsym(RTLD_NEXT,"ftruncate"))(fd,size);
}
off_t lseek(int fd, off_t off, int how) {
    if (inject(how == SEEK_DATA ? "data" : how == SEEK_HOLE ? "hole" : "seek")) return -1;
    if ((how==SEEK_DATA && fault("data")) || (how==SEEK_HOLE && fault("hole"))) { errno=EIO; return -1; }
    return ((typeof(&lseek))dlsym(RTLD_NEXT,"lseek"))(fd,off,how);
}
ssize_t sendfile(int out, int in, off_t *off, size_t count) {
    if (df_virtual==5) {errno=ENOTSOCK;return -1;}
    if (inject("sendfile")) return -1;
    if (fault("short")) {
        if (*off) return 0;
        count = 1;
    }
    return ((typeof(&sendfile))dlsym(RTLD_NEXT,"sendfile"))(out,in,off,count);
}
int fsync(int fd) {
    if (inject("fsync")) return -1;
    if (fault("sync-record")) { errno=EIO; return -1; }
    return ((typeof(&fsync))dlsym(RTLD_NEXT,"fsync"))(fd);
}
int rename(const char *a, const char *b) {
    if (fault("rename-record") && strstr(b,"/volumes.json")) { errno=EIO; return -1; }
    return ((typeof(&rename))dlsym(RTLD_NEXT,"rename"))(a,b);
}

#include <dirent.h>
#include <sys/stat.h>
#include <sys/file.h>
#include <sys/xattr.h>
#include <sys/mount.h>
#include <signal.h>
#define REAL(fn) ((typeof(&fn))dlsym(RTLD_NEXT,#fn))
#define WRAP(ret,fn,params,args,key) ret fn params {if(inject(key)) return -1; return REAL(fn) args;}
WRAP(int,flock,(int fd,int op),(fd,op),"flock")
WRAP(int,fchown,(int fd,uid_t u,gid_t g),(fd,u,g),"fchown")
WRAP(int,fchmod,(int fd,mode_t m),(fd,m),"fchmod")
WRAP(int,futimens,(int fd,const struct timespec t[2]),(fd,t),"futimens")
WRAP(ssize_t,flistxattr,(int fd,char *s,size_t n),(fd,s,n),"listxattr")
WRAP(ssize_t,fgetxattr,(int fd,const char *s,void *v,size_t n),(fd,s,v,n),"getxattr")
int fsetxattr(int fd,const char *name,const void *v,size_t n,int flags) {
    if (inject("setxattr")) return -1;
    if(df_virtual && !strncmp(name,"trusted.",8)) return 0;
    return REAL(fsetxattr)(fd,name,v,n,flags);
}
WRAP(int,mknodat,(int fd,const char *s,mode_t m,dev_t d),(fd,s,m,d),"mknod")
WRAP(int,fchmodat,(int fd,const char *s,mode_t m,int f),(fd,s,m,f),"chmodat")
WRAP(int,fchownat,(int fd,const char *s,uid_t u,gid_t g,int f),(fd,s,u,g,f),"chownat")
WRAP(int,utimensat,(int fd,const char *s,const struct timespec t[2],int f),(fd,s,t,f),"utimensat")
WRAP(int,symlinkat,(const char *s,int fd,const char *d),(s,fd,d),"symlinkat")
WRAP(int,mkdirat,(int fd,const char *s,mode_t m),(fd,s,m),"mkdirat")
WRAP(int,linkat,(int fd,const char *s,int fd2,const char *d,int f),(fd,s,fd2,d,f),"linkat")
WRAP(int,symlink,(const char *s,const char *d),(s,d),"symlink")
WRAP(int,mkdir,(const char *s,mode_t m),(s,m),"mkdir")
WRAP(int,chmod,(const char *s,mode_t m),(s,m),"chmod")
int syncfs(int fd) {if(inject("syncfs")) return -1; return df_virtual ? 0 : REAL(syncfs)(fd);}
DIR *fdopendir(int fd) {if(inject("fdopendir")) return NULL; return REAL(fdopendir)(fd);}
static int late_directory(DIR *s) {
    const char *path=getenv("EXPORTS_LATE_DIRECTORY");
    if (!path) return 0;
    char fd[64],actual[4096];
    snprintf(fd,sizeof(fd),"/proc/self/fd/%d",dirfd(s));
    ssize_t n=readlink(fd,actual,sizeof(actual));
    return n>=0 && (size_t)n==strlen(path) && !memcmp(actual,path,n);
}
#define READDIR(fn,entry) struct entry *fn(DIR *s) { \
    if(inject("readdir")) return NULL; \
    struct entry *r=REAL(fn)(s); if (!r && late_directory(s)) errno=EIO; return r; }
READDIR(readdir,dirent)
READDIR(readdir64,dirent64)
WRAP(int,ftruncate64,(int fd,off64_t n),(fd,n),"truncate")
ssize_t sendfile64(int out,int in,off64_t *off,size_t n) {
    if(df_virtual==5) {errno=ENOTSOCK;return -1;}
    if(inject("sendfile")) return -1;
    return REAL(sendfile64)(out,in,off,n);
}
off64_t lseek64(int fd,off64_t off,int how) {
    if(inject(how == SEEK_DATA ? "data" : how == SEEK_HOLE ? "hole" : "seek")) return -1;
    return REAL(lseek64)(fd,off,how);
}
#define OPENAT(fn) int fn(int fd,const char *name,int flags,...) { \
    mode_t mode=0; if ((flags & O_TMPFILE)==O_TMPFILE || flags & O_CREAT) { \
        va_list args; va_start(args,flags); mode=va_arg(args,int); va_end(args); } \
    if(inject(!strcmp(name,"..") ? "parent" : "openat")) return -1; \
    return REAL(fn)(fd,name,flags,mode); }
OPENAT(openat)
OPENAT(openat64)
/* Namespace effects in the differential entry are entirely virtual. */
#define VIRTUAL(fn,params) int fn params {df_record(#fn); if (inject(#fn)) return -1; \
    if(df_virtual) return 0; errno=EPERM; return -1;}
VIRTUAL(mount,(const char *s,const char *t,const char *k,unsigned long f,const void *d))
VIRTUAL(unshare,(int flags))
VIRTUAL(sethostname,(const char *name,size_t len))
VIRTUAL(umount2,(const char *path,int flags))
VIRTUAL(pivot_root,(const char *from,const char *to))
int chdir(const char *path) {
    df_record("chdir");
    if(inject("chdir")) return -1;
    if(df_virtual==2) return 0;
    return REAL(chdir)(path);
}
int execv(const char *path,char *const argv[]) {
    df_record("execv");
    if(inject("execv")) return -1;
    if(df_virtual==2 || !strcmp(path,"/usr/bin/ganesha.nfsd")) {errno=ENOEXEC;return -1;}
    return REAL(execv)(path,argv);
}
extern int __xmknodat(int,int,const char *,mode_t,dev_t *);
WRAP(int,__xmknodat,(int ver,int fd,const char *s,mode_t m,dev_t *d),(ver,fd,s,m,d),"mknod")
extern int __fxstatat64(int,int,const char *,struct stat64 *,int);
WRAP(int,__fxstatat64,(int ver,int fd,const char *p,struct stat64 *buf,int flags),(ver,fd,p,buf,flags),"statat")
WRAP(int,fstatat,(int fd,const char *p,struct stat *buf,int flags),(fd,p,buf,flags),"statat")
extern int __fxstat64(int,int,struct stat64 *);
WRAP(int,__fxstat64,(int ver,int fd,struct stat64 *s),(ver,fd,s),"fstat")
WRAP(int,fstat,(int fd,struct stat *s),(fd,s),"fstat")

static int forwarded_fcntl(const char *symbol,int fd,int cmd,va_list args) {
    long arg=0;
    switch(cmd) {
    case F_GETFD: case F_GETFL: case F_GETOWN: case F_GETSIG: case F_GETLEASE:
    case F_GETPIPE_SZ: case F_GET_SEALS: break;
    case F_GETLK: case F_SETLK: case F_SETLKW: case F_OFD_GETLK: case F_OFD_SETLK: case F_OFD_SETLKW:
    case F_GETOWN_EX: case F_SETOWN_EX: case F_GET_RW_HINT: case F_SET_RW_HINT:
        arg=(long)va_arg(args,void *); break;
    default: arg=va_arg(args,int); break;
    }
    if ((cmd==F_DUPFD_CLOEXEC || cmd==F_DUPFD) && inject("dup")) return -1;
    int (*next)(int,int,...)=dlsym(RTLD_NEXT,symbol);
    return next(fd,cmd,arg);
}
#define FCNTL(fn) int fn(int fd,int cmd,...) {va_list a;va_start(a,cmd); \
    int r=forwarded_fcntl(#fn,fd,cmd,a);va_end(a);return r;}
FCNTL(fcntl)
FCNTL(fcntl64)
int close(int fd) {
    int rc=REAL(close)(fd);
    return inject("close") ? -1 : rc;
}
int kill(pid_t pid,int signal) {
    if(getenv("EXPORTS_FORBID_SIGNALS")) _exit(91);
    return REAL(kill)(pid,signal);
}
int killpg(pid_t group,int signal) {
    if(getenv("EXPORTS_FORBID_SIGNALS")) _exit(92);
    return REAL(killpg)(group,signal);
}

#include <sys/wait.h>
pid_t waitpid(pid_t pid, int *status, int options) {
    if (df_virtual == 3) {
        inject("waitpid");
        errno = ECHILD;
        return -1;
    }
    return REAL(waitpid)(pid, status, options);
}

#include <sys/random.h>
#include <sys/sysmacros.h>
ssize_t getrandom(void *buf, size_t n, unsigned flags) {
    if (inject("random")) return -1;
    if (df_virtual) {memset(buf,0,n);return n;}
    return REAL(getrandom)(buf,n,flags);
}
WRAP(int,rmdir,(const char *p),(p),"rmdir")
DIR *opendir(const char *p) {if(inject("opendir")) return NULL; return REAL(opendir)(p);}
WRAP(ssize_t,write,(int fd,const void *buf,size_t n),(fd,buf,n),"write")
ssize_t read(int fd, void *buf, size_t n) {
    if (df_virtual && n == 8) {
        struct stat st;
        if (!REAL(fstat)(fd,&st) && S_ISCHR(st.st_mode) && major(st.st_rdev)==1 && minor(st.st_rdev)==9) {
            if (inject("random")) return -1;
            memset(buf,0,n);
            return n;
        }
    }
    if (inject("read")) return -1;
    return REAL(read)(fd,buf,n);
}

WRAP(ssize_t,readlink,(const char *s,char *buf,size_t n),(s,buf,n),"readlink")

/* Identify metadata sites by their fixture argument. Versioned glibc
 * symbols and statx reach the same file on the two runtimes. */
static int metadata_fault(const char *p,int nofollow) {
    if (!df_name[0] || !p) return 0;
    if (nofollow && (!strcmp(p,"/lib") || !strcmp(p,"/bin") || !strcmp(p,"/lib64") || !strcmp(p,"/sbin")))
        return inject("layout-lstat");
    const char *last=strrchr(p,'/');
    if (!nofollow && strstr(p,"fault-tree/src/") && last && last[1]=='n' && last[2]>='0' && last[2]<='9')
        return inject("package-stat");
    return 0;
}
#define META(fn,no,params,args) int fn params {if(metadata_fault(p,no)) return -1; return REAL(fn) args;}
extern int __xstat64(int,const char *,struct stat64 *);
extern int __lxstat64(int,const char *,struct stat64 *);
META(__xstat64,0,(int v,const char *p,struct stat64 *s),(v,p,s))
META(__lxstat64,1,(int v,const char *p,struct stat64 *s),(v,p,s))
META(stat64,0,(const char *p,struct stat64 *s),(p,s))
META(lstat64,1,(const char *p,struct stat64 *s),(p,s))
META(stat,0,(const char *p,struct stat *s),(p,s))
META(lstat,1,(const char *p,struct stat *s),(p,s))
META(statx,f & AT_SYMLINK_NOFOLLOW,(int fd,const char *p,int f,unsigned mask,struct statx *s),(fd,p,f,mask,s))
#include <sys/statvfs.h>
#define WARM_STAT(fn,type) int fn(const char *p,struct type *s) { \
    if(inject("statvfs")) return -1; int status=REAL(fn)(p,s); \
    if(!status && df_virtual==4) s->f_flag |= ST_RDONLY; return status; }
WARM_STAT(statvfs,statvfs)
WARM_STAT(statvfs64,statvfs64)

int closedir(DIR *stream) {int rc=REAL(closedir)(stream);return inject("closedir") ? -1 : rc;}
