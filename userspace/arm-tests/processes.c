/* Children of children, what they share and what not, and how they end. */
#include "oxide.h"
#define PAGES 256
#define PAGE  4096

static char data[PAGES * PAGE];

static int all(char c, int step) { for (int i = 0; i < PAGES; i += step) if (data[i * PAGE + i] != c) return 0; return 1; }

/* A tree: each has two children, down to the last. Returns how many there were. */
static long tree(int depth)
{
    if (!depth) return 1;
    long child[2], sum = 1;
    for (int i = 0; i < 2; i++) if (!(child[i] = call(FORK))) leave(tree(depth - 1));
    for (int i = 0; i < 2; i++) sum += child[i] > 0 ? call(WAIT, child[i]) : 1000;
    return sum;
}

int main(int argc, char **argv)
{
    long me = call(GETPID), child[4];
    EQUAL(tree(5), 63);

    /* Each writes its own letter into its copy of 1 MB. */
    memset(data, 'p', sizeof data);
    for (int i = 0; i < 4; i++) if (!(child[i] = call(FORK))) {
        int ok = call(GETPPID) == me && call(GETPID) != me && all('p', 1);
        for (int j = i; j < PAGES; j += 2) data[j * PAGE + j] = 'a' + i;
        call(YIELD);
        for (int j = i; j < PAGES; j += 2) ok &= data[j * PAGE + j] == 'a' + i;
        for (int j = i + 1; j < PAGES; j += 2) ok &= data[j * PAGE + j] == 'p';
        leave(ok ? 40 + i : 1);
    }
    for (int j = 0; j < PAGES; j++) data[j * PAGE + j] = 'q';
    for (int i = 0; i < 4; i++) EQUAL(call(WAIT, child[i]), 40 + i);
    CHECK(all('q', 1));

    /* Ends that are not its own choice */
    long nowhere = 16; asm("" : "+r"(nowhere)); /* the compiler need not know */
    if (!(child[0] = call(FORK))) { *(volatile int *)nowhere = 1; leave(0); }
    if (!(child[1] = call(FORK))) for (;;);
    if (!(child[2] = call(FORK))) { asm("udf #0"); leave(0); }
    pause_ms(30);
    EQUAL(call(KILL, child[1], 9), 0);
    EQUAL(call(WAIT, child[0]), -11);
    EQUAL(call(WAIT, child[1]), 137);
    EQUAL(call(WAIT, child[2]), -4);
    CHECK(call(WAIT, child[2]) < 0); /* gone */

    /* Killed by someone else while this one waits for it. The other is a child, too. */
    for (int i = 0; i < 5; i++) {
        if (!(child[0] = call(FORK))) { memset(data, 'k', sizeof data); for (;;) call(YIELD); }
        if (!(child[1] = call(FORK))) { pause_ms(30); leave(call(KILL, child[0], 9)); }
        EQUAL(call(WAIT, child[0]), 137);
        EQUAL(call(WAIT, child[1]), 0);
    }
    return 0;
}
