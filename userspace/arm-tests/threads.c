/* Threads that count together, under a lock and without one. */
#include "oxide.h"
#define THREADS 6
#define ROUNDS  20000
/* memory, directory, files, signals; a thread; thread pointer; note the end */
#define FLAGS (0x100 | 0x200 | 0x400 | 0x800 | 0x10000 | 0x80000 | 0x200000)

static atomic_int lock, running[THREADS], bad;
static atomic_long together;
static long under_lock;
static struct { long number; char room[56]; } own[THREADS];

static void take(void)
{
    int free = 0;
    if (atomic_compare_exchange_strong(&lock, &free, 1)) return;
    while (atomic_exchange(&lock, 2)) call(FUTEX, &lock, 0, 2);
}
static void give(void) { if (atomic_exchange(&lock, 0) == 2) call(FUTEX, &lock, 1, 1); }

__attribute__((used)) static void work(void)
{
    long *mine; asm volatile("mrs %0, tpidr_el0" : "=r"(mine));
    double sum = 0;
    for (int i = 0; i < ROUNDS; i++) {
        atomic_fetch_add(&together, 1);
        take(); under_lock++; give();
        sum += *mine * 0.5;
        if (i % 5000 == 0) call(YIELD);
    }
    long *still; asm volatile("mrs %0, tpidr_el0" : "=r"(still));
    if (still != mine || sum != *mine * 0.5 * ROUNDS) bad++;
}
/* A new thread has another stack, so this can't be C. */
long start(long flags, void *stack, void *parent, void *ended, void *own);
asm("start: mov x8, #56\n svc #1\n cbz x0, 2f\n ret\n 2: bl work\n mov x0, #0\n mov x8, #60\n svc #1");

int main(int argc, char **argv)
{
    for (int i = 0; i < THREADS; i++) {
        char *stack = memory(65536);
        own[i].number = i + 1;
        running[i] = 1;
        CHECK(start(FLAGS, stack + 65536, 0, &running[i], &own[i]) > 0);
    }
    /* The kernel clears it at the end of the thread and wakes who waits. */
    for (int i = 0; i < THREADS; i++) while (running[i]) call(FUTEX, &running[i], 0, 1);
    EQUAL(together, THREADS * ROUNDS);
    EQUAL(under_lock, THREADS * ROUNDS);
    EQUAL(bad, 0);
    return 0;
}
