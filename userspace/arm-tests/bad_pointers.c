/* Every call there is, with addresses where the program has nothing. It has to
 * fail; the kernel must not use them. If it does, that ends the program on ARM
 * with signal 11 - and on x86 stops the whole system. */
#include "oxide.h"
#define LAST 450
#define AT_ONCE 16
#define BAD 0x10070000010 /* cut to 32 bits, no process or descriptor either */

/* Not tried: what ends or copies the program, what sends signals (a descriptor
 * would be the number of another program), and what installs the system. */
static int left_out(long n)
{
    return n == EXIT || n == 231 || n == FORK || n == 58 || n == CLONE
        || n == KILL || n == 200 || n == 234 || n == 434 || (n > 330 && n < 400);
}

static long good[8]; /* where an address must be right for the next to be looked at */

static void attempt(long n, int way, const int *fd)
{
    switch (way) {
    case 0: call(n, BAD, 8, 8, 8, 8); break;
    case 1: call(n, BAD, BAD, BAD, BAD, BAD); break;
    case 2: call(n, good, BAD, 8, BAD, 8); break;
    case 3: call(n, good, 8, BAD, 8, BAD); break;
    default: /* the same with each kind of descriptor */
        for (int i = 0; i < 6; i++) {
            call(n, fd[i], BAD, 8, 8, BAD);
            call(n, fd[i], BAD, 16, BAD, BAD);
            call(n, fd[i], 1, BAD, BAD, 8);
        }
    }
}

int main(int argc, char **argv)
{
    int fd[6]; char name[40];
    text(name, "/tmp/c-bad-%d", call(GETPID));
    CHECK(call(PIPE, &fd[0], &fd[1]) >= 0);
    fd[2] = call(OPEN, name, 0x42, 0644);
    fd[3] = call(OPEN, "/", 0);
    fd[4] = call(SOCKET, 2, 1, 0);
    fd[5] = call(SOCKET, 2, 2, 0);
    call(WRITE, fd[1], "something to read", 17);
    call(WRITE, fd[2], "something to read", 17);
    call(UNLINK, name);
    for (int way = 0; way < 5; way++)
        for (long first = 0; first < LAST; first += AT_ONCE) {
            long child[AT_ONCE];
            int started = 0;
            for (long i = 0; i < AT_ONCE; i++) {
                child[i] = 0;
                if (left_out(first + i)) continue;
                if (!(child[i] = call(FORK))) { attempt(first + i, way, fd); leave(0); }
                CHECK(child[i] > 0);
                started++;
            }
            if (started) pause_ms(10); /* some wait for something */
            for (long i = 0; i < AT_ONCE; i++) {
                if (child[i] <= 0) continue;
                call(KILL, child[i], 9);
                long end = call(WAIT, child[i]);
                if (end == -11) { failures++; print("  call %d, way %d: the kernel used a bad address\n", first + i, (long)way); }
            }
        }

    /* The addresses in a list, too; and the kernel's own memory, where nothing
     * would end the program. */
    const long kernel = 0xFFFF000040000000; long list[2] = { 0, 8 };
    for (int i = 0; i < 2; i++) {
        list[0] = i ? kernel : BAD;
        for (int d = 0; d < 6; d++) for (int n = READV; n <= WRITEV; n++) CHECK(call(n, fd[d], list, 1) < 0);
    }
    CHECK(call(READ, fd[0], kernel, 8) < 0 && call(WRITE, fd[1], kernel, 8) < 0 && call(FSTAT, fd[2], kernel) < 0);
    CHECK(call(CLOCK, 1, kernel) < 0 && call(UNAME, kernel) < 0 && call(SYSINFO, kernel) < 0 && call(PIPE, kernel, kernel + 4) < 0);
    CHECK(call(RECV, fd[4], kernel, 8) < 0 && call(SEND, fd[4], kernel, 8) < 0 && call(STAT, "/", kernel) < 0);
    return 0;
}
