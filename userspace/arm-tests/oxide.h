/* What the C test programs for ARM need: OxideOS's own calls and a few helpers.
 * There is no library. A program is one file with a `main`; it passes if that
 * returns 0. Each runs alone, and then all at the same time, so names of files
 * and ports must not collide. The kernel's test build runs them: make test-arm */
#pragma once
#include <arm_neon.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stddef.h>
#include <stdint.h>

typedef unsigned long ulong;

enum {
    READ = 0, WRITE, OPEN, CLOSE, STAT, FSTAT, LSEEK = 8, MMAP, MPROTECT, MUNMAP, BRK,
    PREAD = 17, PWRITE, READV, WRITEV, PIPE = 22, YIELD = 24, SHMGET = 29, SHMAT, DUP2 = 33, GETPID = 39, SOCKET = 41, CONNECT, ACCEPT,
    SENDTO, RECVFROM, BIND = 49, LISTEN, CLONE = 56, FORK, EXEC = 59, EXIT, WAIT, KILL, UNAME,
    SHMDT = 67, FTRUNCATE = 77, RENAME = 82, MKDIR, RMDIR, UNLINK = 87, SYSINFO = 99, GETPPID = 110, FUTEX = 202, CLOCK = 228,
    SEND = 406, RECV, SLEEP = 440, /* a struct of seconds and nanoseconds */
};

static inline long call5(long n, long a, long b, long c, long d, long e)
{
    register long x8 asm("x8") = n, x0 asm("x0") = a, x1 asm("x1") = b, x2 asm("x2") = c, x3 asm("x3") = d, x4 asm("x4") = e;
    asm volatile("svc #1" : "+r"(x0) : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4) : "memory", "cc");
    return x0;
}
#define FIVE(n, a, b, c, d, e, ...) call5(n, (long)(a), (long)(b), (long)(c), (long)(d), (long)(e))
#define call(...) FIVE(__VA_ARGS__, 0, 0, 0, 0, 0)

/* The compiler calls these by itself. */
__attribute__((used)) void *memcpy(void *to, const void *from, size_t n)
{
    char *t = to; const char *f = from;
    for (; n >= 16; n -= 16, t += 16, f += 16) vst1q_u8((uint8_t *)t, vld1q_u8((const uint8_t *)f));
    while (n--) *t++ = *f++;
    return to;
}
__attribute__((used)) void *memset(void *to, int c, size_t n)
{
    char *t = to;
    for (; n >= 16; n -= 16, t += 16) vst1q_u8((uint8_t *)t, vdupq_n_u8(c));
    while (n--) *t++ = c;
    return to;
}
__attribute__((used)) int memcmp(const void *a, const void *b, size_t n)
{
    const unsigned char *x = a, *y = b;
    for (; n--; x++, y++) if (*x != *y) return *x - *y;
    return 0;
}
static size_t length(const char *s) { size_t n = 0; while (s[n]) n++; return n; }

/* %s, %d (long), %x (ulong) */
static char *format(char *to, const char *f, va_list args)
{
    for (; *f; f++) {
        if (*f != '%') { *to++ = *f; continue; }
        char digits[24]; int n = 0;
        switch (*++f) {
        case 's': for (const char *s = va_arg(args, char *); *s;) *to++ = *s++; break;
        case 'd': case 'x': {
            ulong base = *f == 'x' ? 16 : 10, v = va_arg(args, long);
            if (base == 10 && (long)v < 0) { *to++ = '-'; v = -v; }
            do digits[n++] = "0123456789abcdef"[v % base]; while (v /= base);
            while (n) *to++ = digits[--n];
        }
        }
    }
    *to = 0;
    return to;
}
static void print(const char *f, ...)
{
    char line[512]; va_list args;
    va_start(args, f); char *end = format(line, f, args); va_end(args);
    call(WRITE, 1, line, end - line); /* in one piece: others write, too */
}
static void text(char *to, const char *f, ...) { va_list args; va_start(args, f); format(to, f, args); va_end(args); }

static int failures;
#define CHECK(x) do { if (!(x)) { failures++; print("  %s:%d: %s\n", __FILE__, (long)__LINE__, #x); } } while (0)
/* Both values are shown if they differ. */
#define EQUAL(a, b) do { long a_ = (long)(a), b_ = (long)(b); if (a_ != b_) { failures++; \
    print("  %s:%d: %s is %d, not %d\n", __FILE__, (long)__LINE__, #a, a_, b_); } } while (0)

_Noreturn static void leave(int code) { for (;;) call(EXIT, code); }
static void pause_ms(long ms) { long t[2] = { ms / 1000, ms % 1000 * 1000000 }; call(SLEEP, t); }
static void *memory(ulong size) { long p = call(MMAP, 0, size); return p < 0 ? NULL : (void *)p; }

/* Numbers that look random, the same each time. */
static ulong next(ulong *seed) { *seed ^= *seed << 13; *seed ^= *seed >> 7; return *seed ^= *seed << 17; }

int main(int argc, char **argv);
__attribute__((used)) static void begin(long *stack)
{
    int r = main(stack[0], (char **)(stack + 1));
    leave(r ? r : failures ? 1 : 0);
}
asm(".globl _start\n_start: mov x29, xzr\n mov x30, xzr\n mov x0, sp\n b begin");
