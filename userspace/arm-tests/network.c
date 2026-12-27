/* TCP and UDP between two programs on this machine. */
#include "oxide.h"
#define SIZE 200000
#define AGAIN (-11)

struct address { uint16_t family, port; uint32_t host; char zero[8]; };
static struct address here(int port) { return (struct address){ 2, __builtin_bswap16(port), __builtin_bswap32(0x7F000001), "" }; }

/* These calls do not wait. Gives up after about 3 s. */
#define PATIENT(x) ({ long r_; for (int i_ = 0; (r_ = (x)) == AGAIN && i_ < 300; i_++) pause_ms(10); r_; })

int main(int argc, char **argv)
{
    int port = 20000 + call(GETPID) % 10000;
    struct address at = here(port), from;
    long server = call(SOCKET, 2, 1, 0), udp = call(SOCKET, 2, 2, 0);
    EQUAL(call(BIND, server, &at, sizeof at), 0);
    EQUAL(call(LISTEN, server, 2), 0);
    EQUAL(call(BIND, udp, &at, sizeof at), 0);

    long child = call(FORK);
    if (!child) {
        long s = call(SOCKET, 2, 1, 0);
        EQUAL(PATIENT(call(CONNECT, s, &at, sizeof at)), 0);
        static unsigned char buf[4000]; long sent = 0;
        while (sent < SIZE) {
            for (int i = 0; i < 4000; i++) buf[i] = (sent + i) * 7 >> 2;
            long n = PATIENT(call(SEND, s, buf, SIZE - sent < 4000 ? SIZE - sent : 4000));
            if (n <= 0) { EQUAL(n, 4000); break; }
            sent += n;
        }
        char reply[4] = "";
        EQUAL(PATIENT(call(RECV, s, reply, 4)), 4);
        CHECK(!memcmp(reply, "done", 4));
        long u = call(SOCKET, 2, 2, 0);
        EQUAL(PATIENT(call(SENDTO, u, "hello", 5, 0, &at)), 5);
        leave(failures ? 1 : 33);
    }
    long s = PATIENT(call(ACCEPT, server));
    CHECK(s >= 0);
    static unsigned char buf[4096]; long got = 0, wrong = 0;
    while (got < SIZE) {
        long n = PATIENT(call(RECV, s, buf, sizeof buf));
        if (n <= 0) break;
        for (long i = 0; i < n; i++, got++) wrong += buf[i] != (unsigned char)(got * 7 >> 2);
    }
    EQUAL(got, SIZE);
    EQUAL(wrong, 0);
    EQUAL(PATIENT(call(SEND, s, "done", 4)), 4);
    EQUAL(PATIENT(call(RECVFROM, udp, buf, sizeof buf, 0, &from)), 5);
    CHECK(!memcmp(buf, "hello", 5));
    CHECK(call(SEND, s, (void *)16, 4) < 0 && call(CONNECT, s, (void *)16, 16) < 0); /* no such memory */
    EQUAL(call(WAIT, child), 33);
    return 0;
}
