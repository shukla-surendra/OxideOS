/* Taking and giving back memory in a thousand pieces, and what each holds. */
#include "oxide.h"
#define PAGE 4096UL

static struct { ulong *at, size, mark; } piece[64];

static int holds(int i)
{
    for (ulong j = 0; j < piece[i].size / 8; j += 61) if (piece[i].at[j] != piece[i].mark + j) return 0;
    return 1;
}
__attribute__((noinline)) static long deep(int n)
{
    volatile char room[8000]; room[0] = n; room[7999] = 1;
    return n ? deep(n - 1) + room[7999] + (room[0] != (char)n) : 0;
}

/* A segment stays as it is, whoever ends while using it. */
static void segment(void)
{
    long id = call(SHMGET, 0x53484D, 3 * PAGE, 0);
    ulong *at = (ulong *)call(SHMAT, id);
    CHECK(id >= 0 && (long)at > 0);
    if (id < 0 || (long)at <= 0) return;
    for (int i = 0; i < 3; i++) at[i * 512] = 100 + i;
    for (int round = 0; round < 5; round++) {
        if (!round) at[1] = at[513] = 0;
        long child = call(FORK);
        if (!child) { /* and its child, without attaching */
            long other = call(FORK);
            if (!other) { at[1]++; leave(0); }
            call(WAIT, other); at[513]++;
            leave(at[1] == round + 1UL ? 0 : 1);
        }
        EQUAL(call(WAIT, child), 0);
        /* What the kernel gives out next must not be the segment. */
        ulong *new = memory(64 * PAGE);
        for (int i = 0; i < 64; i++) new[i * 512] = ~0UL;
        CHECK(at[0] == 100 && at[512] == 101 && at[1024] == 102);
        call(MUNMAP, new, 64 * PAGE);
    }
    EQUAL(at[1], 5); EQUAL(at[513], 5);
    EQUAL(call(SHMDT, at), 0);
    CHECK(call(SHMDT, at) < 0 && call(PIPE, at, at + 1) < 0);
    EQUAL(call(SHMAT, id), at);
    CHECK(at[0] == 100 && at[1] == 5);
}

int main(int argc, char **argv)
{
    segment();
    ulong seed = 88172645463325252;
    int wrong = 0;
    for (int round = 0; round < 1000; round++) {
        int i = next(&seed) % 64;
        if (piece[i].at) {
            wrong += !holds(i);
            wrong += call(MUNMAP, piece[i].at, piece[i].size) != 0;
            piece[i].at = NULL;
        } else {
            piece[i].size = (next(&seed) % 40 + 1) * PAGE;
            piece[i].at = memory(piece[i].size);
            piece[i].mark = next(&seed);
            if (!piece[i].at) { wrong++; continue; }
            for (ulong j = 0; j < piece[i].size / 8; j++) { wrong += piece[i].at[j] != 0; piece[i].at[j] = piece[i].mark + j; }
        }
    }
    for (int i = 0; i < 64; i++) if (piece[i].at) wrong += !holds(i);
    EQUAL(wrong, 0);

    /* Much more than there is; only what is used counts. */
    char *much = memory(64UL << 30);
    CHECK(much);
    for (ulong i = 0; much && i < 64; i++) much[i << 30] = i + 1;
    for (ulong i = 0; much && i < 64; i++) CHECK(much[i << 30] == (char)(i + 1) && !much[(i << 30) + PAGE]);
    CHECK(call(MUNMAP, much, 64UL << 30) == 0);

    /* The heap grows a little at a time. */
    char *heap = (char *)call(BRK, 0), *end = heap;
    for (int i = 0; i < 300; i++) { EQUAL(call(BRK, end + 1000), end + 1000); memset(end, i, 1000); end += 1000; }
    for (int i = 0; i < 300; i++) if (heap[i * 1000] != (char)i || heap[i * 1000 + 999] != (char)i) { CHECK(!"heap keeps its contents"); break; }

    EQUAL(deep(800), 800); /* 6 MB of stack */

    /* Pages of different rights next to each other */
    char *p = memory(3 * PAGE);
    p[0] = 1; p[PAGE] = 2; p[2 * PAGE] = 3;
    EQUAL(call(MPROTECT, p + PAGE, PAGE, 0), 0);
    CHECK(call(PIPE, p + PAGE, p) < 0 && p[0] == 1 && p[2 * PAGE] == 3);
    EQUAL(call(MPROTECT, p + PAGE, PAGE, 3), 0);
    EQUAL(p[PAGE], 2);
    return 0;
}
