// Lets every call through, and notes in SEEN_LOG each one on a path under SEEN_ROOT that the system answers with ESTALE (or with SEEN_ERRNO).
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
#include <time.h>
static long env(const char *n, long d) { const char *v = getenv(n); return v && *v ? atol(v) : d; }
static const char *root(void) { static const char *r; if (!r) { r = getenv("SEEN_ROOT"); if (!r) r = "/nowhere"; } return r; }
static int under(const char *p) { size_t n = strlen(root()); return p && !strncmp(p, root(), n) && (p[n] == '/' || !p[n]); }
static void saw(const char *call, const char *p) {
  int saved = errno; long wanted = env("SEEN_ERRNO", ESTALE); if (wanted ? saved != wanted : 0) return; // 0: any error
  const char *l = getenv("SEEN_LOG"); if (!l || (p && p[0] == '/' && !under(p))) { errno = saved; return; }
  int fd = open(l, O_WRONLY | O_CREAT | O_APPEND, 0644);
  if (fd >= 0) { char b[MAXPATHLEN + 100]; int k = snprintf(b, sizeof b, "%llu %d %s %s\n", clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000000, saved, call, p ? (under(p) ? p + strlen(root()) : p) : "(no path for it)"); write(fd, b, k); close(fd); }
  errno = saved;
}

static const char *of(int fd, char *b) { return fcntl(fd, F_GETPATH, b) == 0 ? b : NULL; }
static const char *at(int d, const char *p, char *b) {
  if (p[0] == '/') return p;
  char h[MAXPATHLEN]; const char *f = d == AT_FDCWD ? getcwd(h, sizeof h) : of(d, h);
  if (!f) return NULL; snprintf(b, MAXPATHLEN, "%s/%s", f, p); return b;
}
static int s_open(const char *p, int f, ...) { mode_t m = 0; if (f & O_CREAT) { va_list a; va_start(a, f); m = va_arg(a, int); va_end(a); } int out_ = open(p, f, m); if (out_ < 0) { int err_ = errno; const char *q_ = p; errno = err_; saw("open", q_); } return out_; }
static int s_openat(int d, const char *q, int f, ...) { mode_t m = 0; if (f & O_CREAT) { va_list a; va_start(a, f); m = va_arg(a, int); va_end(a); } char b[MAXPATHLEN]; int out_ = openat(d, q, f, m); if (out_ < 0) { int err_ = errno; const char *q_ = at(d, q, b); errno = err_; saw("openat", q_); } return out_; }
static int s_stat(const char *p, struct stat *s) { int out_ = stat(p, s); if (out_ < 0) { int err_ = errno; const char *q_ = p; errno = err_; saw("stat", q_); } return out_; }
static int s_lstat(const char *p, struct stat *s) { int out_ = lstat(p, s); if (out_ < 0) { int err_ = errno; const char *q_ = p; errno = err_; saw("lstat", q_); } return out_; }
static int s_fstat(int fd, struct stat *s) { int out_ = fstat(fd, s); if (out_ < 0) { int err_ = errno; char b[MAXPATHLEN]; const char *p = of(fd, b); errno = err_; saw("fstat", p); } return out_; }
static int s_fstatat(int d, const char *q, struct stat *s, int f) { char b[MAXPATHLEN]; int out_ = fstatat(d, q, s, f); if (out_ < 0) { int err_ = errno; const char *q_ = at(d, q, b); errno = err_; saw("fstatat", q_); } return out_; }
static ssize_t s_read(int fd, void *v, size_t n) { ssize_t out_ = read(fd, v, n); if (out_ < 0) { int err_ = errno; char b[MAXPATHLEN]; const char *p = of(fd, b); errno = err_; saw("read", p); } return out_; }
static ssize_t s_pread(int fd, void *v, size_t n, off_t o) { ssize_t out_ = pread(fd, v, n, o); if (out_ < 0) { int err_ = errno; char b[MAXPATHLEN]; const char *p = of(fd, b); errno = err_; saw("pread", p); } return out_; }
static ssize_t s_write(int fd, const void *v, size_t n) { ssize_t out_ = write(fd, v, n); if (out_ < 0) { int err_ = errno; char b[MAXPATHLEN]; const char *p = of(fd, b); errno = err_; saw("write", p); } return out_; }
static ssize_t s_pwrite(int fd, const void *v, size_t n, off_t o) { ssize_t out_ = pwrite(fd, v, n, o); if (out_ < 0) { int err_ = errno; char b[MAXPATHLEN]; const char *p = of(fd, b); errno = err_; saw("pwrite", p); } return out_; }
static ssize_t s_writev(int fd, const struct iovec *v, int n) { ssize_t out_ = writev(fd, v, n); if (out_ < 0) { int err_ = errno; char b[MAXPATHLEN]; const char *p = of(fd, b); errno = err_; saw("writev", p); } return out_; }
static int s_fsync(int fd) { int out_ = fsync(fd); if (out_ < 0) { int err_ = errno; char b[MAXPATHLEN]; const char *p = of(fd, b); errno = err_; saw("fsync", p); } return out_; }
static int s_ftruncate(int fd, off_t n) { int out_ = ftruncate(fd, n); if (out_ < 0) { int err_ = errno; char b[MAXPATHLEN]; const char *p = of(fd, b); errno = err_; saw("ftruncate", p); } return out_; }
static int s_futimens(int fd, const struct timespec t[2]) { int out_ = futimens(fd, t); if (out_ < 0) { int err_ = errno; char b[MAXPATHLEN]; const char *p = of(fd, b); errno = err_; saw("futimens", p); } return out_; }
static int s_fsetattrlist(int fd, void *l, void *v, size_t n, uint32_t o) { int out_ = fsetattrlist(fd, l, v, n, o); if (out_ < 0) { int err_ = errno; char b[MAXPATHLEN]; const char *p = of(fd, b); errno = err_; saw("fsetattrlist", p); } return out_; }
static int s_fchmod(int fd, mode_t m) { int out_ = fchmod(fd, m); if (out_ < 0) { int err_ = errno; char b[MAXPATHLEN]; const char *p = of(fd, b); errno = err_; saw("fchmod", p); } return out_; }
static int s_fcntl(int fd, int c, ...) { va_list a; va_start(a, c); void *v = va_arg(a, void *); va_end(a); int out_ = fcntl(fd, c, v); if (out_ < 0 && c == F_FULLFSYNC) { int err_ = errno; char b[MAXPATHLEN]; const char *p = of(fd, b); errno = err_; saw("F_FULLFSYNC", p); } return out_; }
static int s_rename(const char *f, const char *t) { int out_ = rename(f, t); if (out_ < 0) { int err_ = errno; const char *q_ = t; errno = err_; saw("rename to", q_); } return out_; }
static int s_unlink(const char *p) { int out_ = unlink(p); if (out_ < 0) { int err_ = errno; const char *q_ = p; errno = err_; saw("unlink", q_); } return out_; }
static int s_unlinkat(int d, const char *q, int f) { char b[MAXPATHLEN]; int out_ = unlinkat(d, q, f); if (out_ < 0) { int err_ = errno; const char *q_ = at(d, q, b); errno = err_; saw("unlinkat", q_); } return out_; }
static int s_mkdir(const char *p, mode_t m) { int out_ = mkdir(p, m); if (out_ < 0) { int err_ = errno; const char *q_ = p; errno = err_; saw("mkdir", q_); } return out_; }
static int s_rmdir(const char *p) { int out_ = rmdir(p); if (out_ < 0) { int err_ = errno; const char *q_ = p; errno = err_; saw("rmdir", q_); } return out_; }
static int s_access(const char *p, int m) { int out_ = access(p, m); if (out_ < 0) { int err_ = errno; const char *q_ = p; errno = err_; saw("access", q_); } return out_; }
static int s_chmod(const char *p, mode_t m) { int out_ = chmod(p, m); if (out_ < 0) { int err_ = errno; const char *q_ = p; errno = err_; saw("chmod", q_); } return out_; }
static DIR *s_opendir(const char *p) { DIR *out_ = opendir(p); if (!out_) { int err_ = errno; const char *q_ = p; errno = err_; saw("opendir", q_); } return out_; }
static int s_readdir_r(DIR *d, struct dirent *e, struct dirent **r) { char b[MAXPATHLEN]; int out_ = readdir_r(d, e, r); if (out_) { const char *q_ = of(dirfd(d), b); errno = out_; saw("readdir", q_); } return out_; }
static int s_statfs(const char *p, struct statfs *s) { int out_ = statfs(p, s); if (out_ < 0) { int err_ = errno; const char *q_ = p; errno = err_; saw("statfs", q_); } return out_; }
static int s_statvfs(const char *p, void *s) { extern int statvfs(const char *, void *); int out_ = statvfs(p, s); if (out_ < 0) { int err_ = errno; const char *q_ = p; errno = err_; saw("statvfs", q_); } return out_; }
static int s_getattrlist(const char *p, void *l, void *v, size_t n, uint32_t o) { int out_ = getattrlist(p, l, v, n, o); if (out_ < 0) { int err_ = errno; const char *q_ = p; errno = err_; saw("getattrlist", q_); } return out_; }
static char *s_realpath(const char *p, char *r) { char *out_ = realpath(p, r); if (!out_) { int err_ = errno; const char *q_ = p; errno = err_; saw("realpath", q_); } return out_; }
static int s_fclonefileat(int fd, int d, const char *q, uint32_t f) { char b[MAXPATHLEN]; int out_ = fclonefileat(fd, d, q, f); if (out_ < 0) { int err_ = errno; const char *q_ = at(d, q, b); errno = err_; saw("fclonefileat to", q_); } return out_; }
static int s_fcopyfile(int fd, int t, copyfile_state_t s, copyfile_flags_t f) { int out_ = fcopyfile(fd, t, s, f); if (out_ < 0) { int err_ = errno; char b[MAXPATHLEN]; const char *p = of(fd, b); errno = err_; saw("fcopyfile", p); } return out_; }
static int s_link(const char *f, const char *t) { int out_ = link(f, t); if (out_ < 0) { int err_ = errno; const char *q_ = t; errno = err_; saw("link to", q_); } return out_; }
static int s_linkat(int d, const char *f, int e, const char *t, int g) { char b[MAXPATHLEN]; int out_ = linkat(d, f, e, t, g); if (out_ < 0) { int err_ = errno; const char *q_ = at(e, t, b); errno = err_; saw("linkat to", q_); } return out_; }
static int s_renameatx(int d, const char *f, int e, const char *t, unsigned g) { char b[MAXPATHLEN]; int out_ = renameatx_np(d, f, e, t, g); if (out_ < 0) { int err_ = errno; const char *q_ = at(e, t, b); errno = err_; saw("renameatx to", q_); } return out_; }
extern int statvfs(const char *, void *);
#define I(n, o) {(const void *)n, (const void *)o}
__attribute__((used, section("__DATA,__interpose"))) static struct { const void *r, *o; } table[] = {
  I(s_open, open), I(s_openat, openat), I(s_stat, stat), I(s_lstat, lstat), I(s_fstat, fstat), I(s_fstatat, fstatat), I(s_read, read), I(s_pread, pread),
  I(s_write, write), I(s_pwrite, pwrite), I(s_writev, writev), I(s_fsync, fsync), I(s_ftruncate, ftruncate), I(s_futimens, futimens), I(s_fsetattrlist, fsetattrlist),
  I(s_fchmod, fchmod), I(s_fcntl, fcntl), I(s_rename, rename), I(s_unlink, unlink), I(s_unlinkat, unlinkat), I(s_mkdir, mkdir), I(s_rmdir, rmdir), I(s_access, access),
  I(s_chmod, chmod), I(s_opendir, opendir), I(s_readdir_r, readdir_r), I(s_statfs, statfs), I(s_statvfs, statvfs), I(s_getattrlist, getattrlist), I(s_realpath, realpath),
  I(s_fclonefileat, fclonefileat), I(s_fcopyfile, fcopyfile), I(s_link, link), I(s_linkat, linkat), I(s_renameatx, renameatx_np)};
