// Notes each change and each flush under COUNT_ROOT in COUNT_LOG: microseconds, how long it took, call, path. A stat of /stage/<x> is noted too.
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/clonefile.h>
#include <copyfile.h>
#include <sys/param.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>
static long long now(void) { return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000; }
static const char *root(void) { static const char *r; if (!r) { r = getenv("COUNT_ROOT"); if (!r) r = "/nowhere"; } return r; }
static int under(const char *p) { size_t n = strlen(root()); return p && ((!strncmp(p, root(), n) && (p[n] == '/' || !p[n])) || !strncmp(p, "/stage/", 7)); }
static void note(const char *call, const char *p, long long since) {
  int saved = errno; if (!under(p)) return;
  static int log = -1; if (log < 0) log = open(getenv("COUNT_LOG"), O_WRONLY | O_CREAT | O_APPEND, 0644);
  long long t = now(); char b[MAXPATHLEN + 100]; int k = snprintf(b, sizeof b, "%lld\t%lld\t%s\t%s\n", since, t - since, call, strncmp(p, "/stage/", 7) ? p + strlen(root()) : p); write(log, b, k); errno = saved;
}
static const char *of(int fd, char *b) { return fcntl(fd, F_GETPATH, b) == 0 ? b : NULL; }
static const char *at(int d, const char *p, char *b) {
  if (p[0] == '/') return p;
  char h[MAXPATHLEN]; const char *f = d == AT_FDCWD ? getcwd(h, sizeof h) : of(d, h);
  if (!f) return NULL; snprintf(b, MAXPATHLEN, "%s/%s", f, p); return b;
}
static int s_open(const char *p, int f, ...) { mode_t m = 0; if (f & O_CREAT) { va_list a; va_start(a, f); m = va_arg(a, int); va_end(a); } long long t = now(); int fresh = f & O_CREAT && access(p, F_OK); int r = open(p, f, m); if (r >= 0 && fresh) note("create", p, t); return r; }
static int s_stat(const char *p, struct stat *s) { if (!strncmp(p, "/stage/", 7)) note("stage", p, now()); return stat(p, s); }
static int s_fsync(int fd) { char b[MAXPATHLEN]; const char *p = of(fd, b); long long t = now(); int r = fsync(fd); note("fsync", p, t); return r; }
static int s_fcntl(int fd, int c, ...) { va_list a; va_start(a, c); void *v = va_arg(a, void *); va_end(a); if (c != F_FULLFSYNC) return fcntl(fd, c, v); char b[MAXPATHLEN]; const char *p = of(fd, b); long long t = now(); int r = fcntl(fd, c, v); note("FULL", p, t); return r; }
static int s_rename(const char *f, const char *t) { long long s = now(); int r = rename(f, t); if (!r) note(under(f) && strstr(f, "/.rbxport-") ? "in" : "rename", t, s); return r; }
static int s_renameatx(int d, const char *f, int e, const char *t, unsigned g) { char b[MAXPATHLEN]; long long s = now(); int r = renameatx_np(d, f, e, t, g); if (!r) note("rename", at(e, t, b), s); return r; }
static int s_unlink(const char *p) { long long s = now(); int r = unlink(p); if (!r) note("unlink", p, s); return r; }
static int s_unlinkat(int d, const char *q, int f) { char b[MAXPATHLEN]; const char *p = at(d, q, b); long long s = now(); int r = unlinkat(d, q, f); if (!r) note("unlink", p, s); return r; }
static int s_mkdir(const char *p, mode_t m) { long long s = now(); int r = mkdir(p, m); if (!r) note("mkdir", p, s); return r; }
static int s_rmdir(const char *p) { long long s = now(); int r = rmdir(p); if (!r) note("rmdir", p, s); return r; }
static int s_link(const char *f, const char *t) { long long s = now(); int r = link(f, t); if (!r) note("link", t, s); return r; }
static int s_linkat(int d, const char *f, int e, const char *t, int g) { char b[MAXPATHLEN]; long long s = now(); int r = linkat(d, f, e, t, g); if (!r) note("link", at(e, t, b), s); return r; }
static int s_fclonefileat(int fd, int d, const char *q, uint32_t f) { char b[MAXPATHLEN]; long long s = now(); int r = fclonefileat(fd, d, q, f); if (!r) note("create", at(d, q, b), s); return r; }
#define I(n, o) {(const void *)n, (const void *)o}
__attribute__((used, section("__DATA,__interpose"))) static struct { const void *r, *o; } table[] = {
  I(s_open, open), I(s_stat, stat), I(s_fsync, fsync), I(s_fcntl, fcntl), I(s_rename, rename), I(s_renameatx, renameatx_np), I(s_unlink, unlink), I(s_unlinkat, unlinkat),
  I(s_mkdir, mkdir), I(s_rmdir, rmdir), I(s_link, link), I(s_linkat, linkat), I(s_fclonefileat, fclonefileat)};
