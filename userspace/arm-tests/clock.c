/* The kernel's clock, sleeping, and the CPU's own counter agree. */
#include "oxide.h"

static long now(void) { long t[2]; EQUAL(call(CLOCK, 1, t), 0); return t[0] * 1000000 + t[1] / 1000; } /* us */
static long counter(void)
{
    ulong n, hz; asm volatile("isb\n mrs %0, cntvct_el0\n mrs %1, cntfrq_el0" : "=r"(n), "=r"(hz));
    return n / (hz / 1000000);
}

int main(int argc, char **argv)
{
    long t = now(), c = counter(), last = t;
    for (int i = 0; i < 2000; i++) { long n = now(); if (n < last) { CHECK(!"goes back"); break; } last = n; }
    pause_ms(120);
    t = now() - t; c = counter() - c;
    CHECK(t >= 110000 && c >= 120000);
    long apart = t > c ? t - c : c - t;
    if (apart > 25000) EQUAL(apart, 0);
    return 0;
}
