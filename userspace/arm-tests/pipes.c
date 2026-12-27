/* 1 MB through a pipe, more than it holds: both sides have to wait. */
#include "oxide.h"
#define SIZE (1 << 20)

int main(int argc, char **argv)
{
    int to[2], from[2];
    CHECK(call(PIPE, &to[0], &to[1]) >= 0 && call(PIPE, &from[0], &from[1]) >= 0);
    long child = call(FORK);
    if (!child) {
        /* Sends back what it gets, each byte one more, until there is no more. */
        call(CLOSE, to[1]); call(CLOSE, from[0]);
        CHECK(call(DUP2, to[0], 0) == 0);
        static unsigned char buf[5000]; long n, sum = 0;
        while ((n = call(READ, 0, buf, sizeof buf)) > 0) {
            for (long i = 0; i < n; i++) buf[i]++;
            for (long at = 0, w; at < n; at += w) if ((w = call(WRITE, from[1], buf + at, n - at)) <= 0) leave(2);
            sum += n;
        }
        leave(n == 0 && sum == SIZE && !failures ? 21 : 3);
    }
    call(CLOSE, to[0]); call(CLOSE, from[1]);
    long writer = call(FORK);
    if (!writer) {
        call(CLOSE, from[0]);
        unsigned char buf[3000]; long at = 0;
        while (at < SIZE) {
            long n = SIZE - at < 3000 ? SIZE - at : 3000;
            for (long i = 0; i < n; i++) buf[i] = (at + i) * 31 >> 3;
            if (call(WRITE, to[1], buf, n) != n) leave(4);
            at += n;
        }
        leave(22);
    }
    call(CLOSE, to[1]);
    unsigned char buf[4096]; long at = 0, wrong = 0, n;
    while ((n = call(READ, from[0], buf, sizeof buf)) > 0)
        for (long i = 0; i < n; i++, at++) wrong += buf[i] != (unsigned char)((at * 31 >> 3) + 1);
    EQUAL(n, 0);
    EQUAL(at, SIZE);
    EQUAL(wrong, 0);
    EQUAL(call(WAIT, child), 21);
    EQUAL(call(WAIT, writer), 22);
    return 0;
}
