/* OxideOS system calls the NetSurf port uses besides the Linux ones: 1000
 * and the kernel's number, since Linux has calls of its own from 400 on. */
#ifndef OXIDE_SYS_H
#define OXIDE_SYS_H

enum {
    OXIDE_GUI_CREATE = 1425,
    OXIDE_GUI_DESTROY = 1426,
    OXIDE_GUI_PRESENT = 1429,
    OXIDE_GUI_POLL_EVENT = 1430,
    OXIDE_GUI_GET_SIZE = 1431,
    OXIDE_DNS_RESOLVE = 1435,
    OXIDE_CLIPBOARD_SET = 1436,
    OXIDE_CLIPBOARD_GET = 1437,
    OXIDE_GUI_BLIT = 1439,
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
