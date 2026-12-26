/* OxideOS system calls the NetSurf port uses besides the Linux ones. */
#ifndef OXIDE_SYS_H
#define OXIDE_SYS_H

enum {
    OXIDE_GUI_CREATE = 425,
    OXIDE_GUI_DESTROY = 426,
    OXIDE_GUI_PRESENT = 429,
    OXIDE_GUI_POLL_EVENT = 430,
    OXIDE_GUI_GET_SIZE = 431,
    OXIDE_DNS_RESOLVE = 435,
    OXIDE_CLIPBOARD_SET = 436,
    OXIDE_CLIPBOARD_GET = 437,
    OXIDE_GUI_BLIT = 439,
};

/* Returns the kernel's result as is: negative numbers are errors. */
static inline long oxide_call(long n, long a, long b, long c, long d, long e)
{
    register long r10 __asm__("r10") = d;
    register long r8 __asm__("r8") = e;
    long ret;
    __asm__ volatile("syscall" : "=a"(ret)
                     : "a"(n), "D"(a), "S"(b), "d"(c), "r"(r10), "r"(r8)
                     : "rcx", "r11", "memory");
    return ret;
}

#endif
