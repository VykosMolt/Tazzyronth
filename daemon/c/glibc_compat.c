/*
 * GLIBC compatibility wrappers so Linux x86_64 Tazzyronth release binaries
 * do not pull in GLIBC 2.35/2.38/2.39 versioned symbols when built on rolling
 * distributions, preserving compatibility down to GLIBC 2.34 (Ubuntu 22.04 LTS,
 * Debian 12, Fedora 36+, RHEL/Rocky 9, SteamOS, Mint 21).
 */
#include <stdarg.h>

__asm__(".symver __tazzy_compat_strtol,strtol@GLIBC_2.2.5");
extern long __tazzy_compat_strtol(const char *nptr, char **endptr, int base);

long __wrap___isoc23_strtol(const char *nptr, char **endptr, int base) {
    return __tazzy_compat_strtol(nptr, endptr, base);
}

__asm__(".symver __tazzy_compat_vsscanf,__isoc99_vsscanf@GLIBC_2.7");
extern int __tazzy_compat_vsscanf(const char *str, const char *format, va_list ap);

int __wrap___isoc23_sscanf(const char *str, const char *format, ...) {
    va_list ap;
    va_start(ap, format);
    int rc = __tazzy_compat_vsscanf(str, format, ap);
    va_end(ap);
    return rc;
}

__asm__(".symver __tazzy_compat_hypot,hypot@GLIBC_2.2.5");
extern double __tazzy_compat_hypot(double x, double y);

double __wrap_hypot(double x, double y) {
    return __tazzy_compat_hypot(x, y);
}

/* Rust std probes pidfd_spawnp/pidfd_getpid (GLIBC 2.39) through weak references. Defining them here at
 * address 0 resolves those references locally, so std takes its fallback and no GLIBC_2.39 version is needed. */
__asm__(".globl pidfd_spawnp\n.set pidfd_spawnp, 0\n.globl pidfd_getpid\n.set pidfd_getpid, 0");
