// Put between a process and macOS, it fails calls for files under FAIL_ROOT, while the file FAIL_ARM is there.
// FAIL_AT: the number of the call that fails; 0 only counts them. FAIL_FOR: how many calls in a row for that file (1).
// FAIL_NAME: instead of that, every read of a file whose path ends so, as over a bad block.
// FAIL_WITH: the error (ESTALE). FAIL_LOG: gets each call that failed, and how many calls there were in all.
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <dirent.h>
#include <sys/attr.h>
#include <sys/clonefile.h>
#include <copyfile.h>
#include <sys/mount.h>
#include <sys/param.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/uio.h>
#include <unistd.h>
static atomic_long calls;
static char hit[MAXPATHLEN];
static long left;
static long env(const char *n, long d) { const char *v = getenv(n); return v && *v ? atol(v) : d; }
static const char *root(void) { static const char *r; if (!r) { r = getenv("FAIL_ROOT"); if (!r) r = "/nowhere"; } return r; }
static int under(const char *p) { size_t n = strlen(root()); return p && !strncmp(p, root(), n) && (p[n] == '/' || !p[n]); }
static void note(const char *call, const char *p, long n) {
  const char *l = getenv("FAIL_LOG"); if (!l) return;
  int fd = open(l, O_WRONLY | O_CREAT | O_APPEND, 0644); if (fd < 0) return;
  char b[MAXPATHLEN + 100]; int k = snprintf(b, sizeof b, "%ld %s %s\n", n, call, under(p) ? p + strlen(root()) : p); write(fd, b, k); close(fd);
}
static int fails(const char *call, const char *p) {
  if (!under(p) || !getenv("FAIL_ARM") || access(getenv("FAIL_ARM"), F_OK)) return 0;
  const char *name = getenv("FAIL_NAME");
  if (name) {
    size_t n = strlen(name), all = strlen(p);
    if (strcmp(call, "read") || all < n || strcmp(p + all - n, name)) return 0;
    note(call, p, 0); errno = (int)env("FAIL_WITH", ESTALE); return 1;
  }
  long n = atomic_fetch_add(&calls, 1) + 1, at = env("FAIL_AT", 0);
  if (n == at) { strlcpy(hit, p, sizeof hit); left = env("FAIL_FOR", 1); }
  if (at && n >= at && left > 0 && !strcmp(hit, p)) { left--; note(call, p, n); errno = (int)env("FAIL_WITH", ESTALE); return 1; }
  return 0;
}
static const char *of(int fd, char *b) { return fcntl(fd, F_GETPATH, b) == 0 ? b : NULL; }
static const char *at(int d, const char *p, char *b) {
  if (p[0] == '/') return p;
  char h[MAXPATHLEN]; const char *f = d == AT_FDCWD ? getcwd(h, sizeof h) : of(d, h);
  if (!f) return NULL; snprintf(b, MAXPATHLEN, "%s/%s", f, p); return b;
}
#define FD(call, r) char b[MAXPATHLEN]; int saved = errno; const char *p = of(fd, b); errno = saved; if (fails(call, p)) return r
static int s_open(const char *p, int f, ...) { mode_t m = 0; if (f & O_CREAT) { va_list a; va_start(a, f); m = va_arg(a, int); va_end(a); } if (fails("open", p)) return -1; return open(p, f, m); }
static int s_openat(int d, const char *q, int f, ...) { mode_t m = 0; if (f & O_CREAT) { va_list a; va_start(a, f); m = va_arg(a, int); va_end(a); } char b[MAXPATHLEN]; if (fails("openat", at(d, q, b))) return -1; return openat(d, q, f, m); }
static int s_stat(const char *p, struct stat *s) { if (fails("stat", p)) return -1; return stat(p, s); }
static int s_lstat(const char *p, struct stat *s) { if (fails("lstat", p)) return -1; return lstat(p, s); }
static int s_fstat(int fd, struct stat *s) { FD("fstat", -1); return fstat(fd, s); }
static int s_fstatat(int d, const char *q, struct stat *s, int f) { char b[MAXPATHLEN]; if (fails("fstatat", at(d, q, b))) return -1; return fstatat(d, q, s, f); }
static ssize_t s_read(int fd, void *v, size_t n) { FD("read", -1); return read(fd, v, n); }
static ssize_t s_pread(int fd, void *v, size_t n, off_t o) { FD("pread", -1); return pread(fd, v, n, o); }
static ssize_t s_write(int fd, const void *v, size_t n) { FD("write", -1); return write(fd, v, n); }
static ssize_t s_pwrite(int fd, const void *v, size_t n, off_t o) { FD("pwrite", -1); return pwrite(fd, v, n, o); }
static ssize_t s_writev(int fd, const struct iovec *v, int n) { FD("writev", -1); return writev(fd, v, n); }
static int s_fsync(int fd) { FD("fsync", -1); return fsync(fd); }
static int s_ftruncate(int fd, off_t n) { FD("ftruncate", -1); return ftruncate(fd, n); }
static int s_futimens(int fd, const struct timespec t[2]) { FD("futimens", -1); return futimens(fd, t); }
static int s_fsetattrlist(int fd, void *l, void *v, size_t n, uint32_t o) { FD("fsetattrlist", -1); return fsetattrlist(fd, l, v, n, o); }
static int s_fchmod(int fd, mode_t m) { FD("fchmod", -1); return fchmod(fd, m); }
static int s_fcntl(int fd, int c, ...) { va_list a; va_start(a, c); void *v = va_arg(a, void *); va_end(a); if (c == F_FULLFSYNC) { FD("F_FULLFSYNC", -1); } return fcntl(fd, c, v); }
static int s_rename(const char *f, const char *t) { if (fails("rename to", t) || fails("rename", f)) return -1; return rename(f, t); }
static int s_unlink(const char *p) { if (fails("unlink", p)) return -1; return unlink(p); }
static int s_unlinkat(int d, const char *q, int f) { char b[MAXPATHLEN]; if (fails("unlinkat", at(d, q, b))) return -1; return unlinkat(d, q, f); }
static int s_mkdir(const char *p, mode_t m) { if (fails("mkdir", p)) return -1; return mkdir(p, m); }
static int s_rmdir(const char *p) { if (fails("rmdir", p)) return -1; return rmdir(p); }
static int s_access(const char *p, int m) { if (fails("access", p)) return -1; return access(p, m); }
static int s_chmod(const char *p, mode_t m) { if (fails("chmod", p)) return -1; return chmod(p, m); }
static DIR *s_opendir(const char *p) { if (fails("opendir", p)) return NULL; return opendir(p); }
static int s_readdir_r(DIR *d, struct dirent *e, struct dirent **r) { char b[MAXPATHLEN]; if (fails("readdir", of(dirfd(d), b))) return errno; return readdir_r(d, e, r); }
static int s_statfs(const char *p, struct statfs *s) { if (fails("statfs", p)) return -1; return statfs(p, s); }
static int s_statvfs(const char *p, void *s) { extern int statvfs(const char *, void *); if (fails("statvfs", p)) return -1; return statvfs(p, s); }
static int s_getattrlist(const char *p, void *l, void *v, size_t n, uint32_t o) { if (fails("getattrlist", p)) return -1; return getattrlist(p, l, v, n, o); }
static char *s_realpath(const char *p, char *r) { if (fails("realpath", p)) return NULL; return realpath(p, r); }
static int s_fclonefileat(int fd, int d, const char *q, uint32_t f) { char b[MAXPATHLEN]; if (fails("fclonefileat to", at(d, q, b))) return -1; return fclonefileat(fd, d, q, f); }
static int s_fcopyfile(int fd, int t, copyfile_state_t s, copyfile_flags_t f) { FD("fcopyfile", -1); return fcopyfile(fd, t, s, f); }
static int s_link(const char *f, const char *t) { if (fails("link to", t)) return -1; return link(f, t); }
static int s_linkat(int d, const char *f, int e, const char *t, int g) { char b[MAXPATHLEN]; if (fails("linkat to", at(e, t, b))) return -1; return linkat(d, f, e, t, g); }
static int s_renameatx(int d, const char *f, int e, const char *t, unsigned g) { char b[MAXPATHLEN]; if (fails("renameatx to", at(e, t, b))) return -1; return renameatx_np(d, f, e, t, g); }
__attribute__((destructor)) static void total(void) { long n = atomic_load(&calls); if (n) note("calls in all", "", n); }
extern int statvfs(const char *, void *);
#define I(n, o) {(const void *)n, (const void *)o}
__attribute__((used, section("__DATA,__interpose"))) static struct { const void *r, *o; } table[] = {
  I(s_open, open), I(s_openat, openat), I(s_stat, stat), I(s_lstat, lstat), I(s_fstat, fstat), I(s_fstatat, fstatat), I(s_read, read), I(s_pread, pread),
  I(s_write, write), I(s_pwrite, pwrite), I(s_writev, writev), I(s_fsync, fsync), I(s_ftruncate, ftruncate), I(s_futimens, futimens), I(s_fsetattrlist, fsetattrlist),
  I(s_fchmod, fchmod), I(s_fcntl, fcntl), I(s_rename, rename), I(s_unlink, unlink), I(s_unlinkat, unlinkat), I(s_mkdir, mkdir), I(s_rmdir, rmdir), I(s_access, access),
  I(s_chmod, chmod), I(s_opendir, opendir), I(s_readdir_r, readdir_r), I(s_statfs, statfs), I(s_statvfs, statvfs), I(s_getattrlist, getattrlist), I(s_realpath, realpath),
  I(s_fclonefileat, fclonefileat), I(s_fcopyfile, fcopyfile), I(s_link, link), I(s_linkat, linkat), I(s_renameatx, renameatx_np)};
