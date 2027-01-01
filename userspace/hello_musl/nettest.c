/* Tests of the network inside this machine: 127.0.0.1 and the own address. */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <netdb.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

static int failures;
#define CHECK(x) do { if (!(x)) { failures++; \
    printf("  line %d: %s (errno %d)\n", __LINE__, #x, errno); } } while (0)
#define RUN(x) do { printf("nettest: %s\n", #x); x; } while (0)

static struct sockaddr_in at(const char *ip, int port)
{
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(port) };
    inet_pton(AF_INET, ip, &a.sin_addr);
    return a;
}
static int is(struct sockaddr_in a, const char *ip, int port)
{
    return a.sin_addr.s_addr == inet_addr(ip) && ntohs(a.sin_port) == port;
}
static struct sockaddr_in name(int s, int peer)
{
    struct sockaddr_in a = { 0 };
    socklen_t n = sizeof a;
    CHECK((peer ? getpeername : getsockname)(s, (void *)&a, &n) == 0);
    return a;
}
static int opened(int kind, const char *ip, int port)
{
    struct sockaddr_in a = at(ip, port);
    int s = socket(AF_INET, kind, 0);
    CHECK(s >= 0 && bind(s, (void *)&a, sizeof a) == 0);
    if (kind == SOCK_STREAM) CHECK(listen(s, 8) == 0);
    return s;
}
static int connected(const char *ip, int port)
{
    struct sockaddr_in a = at(ip, port);
    int s = socket(AF_INET, SOCK_STREAM, 0);
    if (connect(s, (void *)&a, sizeof a) == 0) return s;
    close(s);
    return -1;
}

static void *echo(void *listener)
{
    char b[8192];
    int c, n;
    while ((c = accept(*(int *)listener, 0, 0)) >= 0) {
        while ((n = read(c, b, sizeof b)) > 0) if (write(c, b, n) != n) break;
        close(c);
    }
    return 0;
}

static void tcp(void)
{
    int l = opened(SOCK_STREAM, "0.0.0.0", 7001);
    int c = connected("127.0.0.1", 7001);
    struct sockaddr_in from;
    socklen_t n = sizeof from;
    int s = accept(l, (void *)&from, &n);
    CHECK(c >= 0 && s >= 0);
    CHECK(is(name(c, 1), "127.0.0.1", 7001) && is(name(s, 0), "127.0.0.1", 7001));
    CHECK(is(name(c, 0), "127.0.0.1", ntohs(from.sin_port)) && is(from, "127.0.0.1", ntohs(name(s, 1).sin_port)));
    char b[8] = "";
    CHECK(write(c, "hello", 5) == 5 && read(s, b, 8) == 5 && !memcmp(b, "hello", 5));
    CHECK(close(c) == 0 && read(s, b, 8) == 0);
    close(s);
    close(l);
    CHECK(connected("127.0.0.1", 7001) < 0 && errno == ECONNREFUSED);
}

static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec / 1e9; }

static void quick_and_large(void)
{
    static unsigned char out[1 << 20], in[1 << 20];
    int l = opened(SOCK_STREAM, "127.0.0.1", 7002), c;
    pthread_t t;
    pthread_create(&t, 0, echo, &l);
    CHECK((c = connected("127.0.0.1", 7002)) >= 0);
    double start = now();
    char b;
    for (int i = 0; i < 200; i++) if (write(c, "x", 1) != 1 || read(c, &b, 1) != 1) { CHECK(!"answered"); break; }
    double each = (now() - start) / 200 * 1000;
    printf("  %.2f ms for a question and its answer\n", each);
    CHECK(each < 5); /* not once per tick of the clock */

    for (size_t i = 0; i < sizeof out; i++) out[i] = i * 7 + (i >> 11);
    size_t sent = 0, got = 0;
    start = now();
    while (got < sizeof in) {
        struct pollfd p = { c, POLLIN | (sent < sizeof out ? POLLOUT : 0), 0 };
        if (poll(&p, 1, 5000) <= 0) { CHECK(!"goes on"); break; }
        if (p.revents & POLLOUT) {
            ssize_t n = send(c, out + sent, sizeof out - sent > 4096 ? 4096 : sizeof out - sent, MSG_DONTWAIT);
            if (n > 0) sent += n;
        }
        if (p.revents & POLLIN) { ssize_t n = read(c, in + got, sizeof in - got); if (n <= 0) break; got += n; }
    }
    CHECK(got == sizeof in && !memcmp(in, out, sizeof in));
    printf("  1 MB there and back in %.2f s\n", now() - start);
    close(c);

    int ok = 0;
    for (int i = 0; i < 300; i++) { /* more than there are sockets */
        c = connected("127.0.0.1", 7002);
        ok += c >= 0 && write(c, "y", 1) == 1 && read(c, &b, 1) == 1 && b == 'y';
        close(c);
    }
    CHECK(ok == 300);
    pthread_cancel(t);
}

static void taken(void)
{
    int l = opened(SOCK_STREAM, "0.0.0.0", 7003), s = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a = at("127.0.0.1", 7003), other = at("10.9.9.9", 7004), any = at("127.0.0.1", 0);
    CHECK(bind(s, (void *)&a, sizeof a) == -1 && errno == EADDRINUSE);
    CHECK(bind(s, (void *)&other, sizeof other) == -1 && errno == EADDRNOTAVAIL);
    CHECK(bind(s, (void *)&any, sizeof any) == 0 && name(s, 0).sin_port != 0);
    close(l);
    close(s);
    l = opened(SOCK_STREAM, "0.0.0.0", 7003);
    close(l);
}

static void udp(void)
{
    int s = opened(SOCK_DGRAM, "0.0.0.0", 7005), c = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in to = at("127.0.0.1", 7005), from;
    socklen_t n = sizeof from;
    char b[16];
    CHECK(sendto(c, "ask", 3, 0, (void *)&to, sizeof to) == 3);
    CHECK(recvfrom(s, b, 16, 0, (void *)&from, &n) == 3 && is(from, "127.0.0.1", ntohs(name(c, 0).sin_port)));
    CHECK(sendto(s, "answer", 6, 0, (void *)&from, sizeof from) == 6);
    CHECK(recvfrom(c, b, 16, 0, (void *)&from, &n) == 6 && is(from, "127.0.0.1", 7005));
    CHECK(connect(c, (void *)&to, sizeof to) == 0 && send(c, "more", 4, 0) == 4 && recv(s, b, 16, 0) == 4);

    /* Several with one call. There is room for three, two have come. */
    struct mmsghdr out[2] = {0}, in[3] = {0};
    struct iovec parts[2] = {{"one", 3}, {"three", 5}}, room[3];
    char got[3][16];
    for (int i = 0; i < 2; i++) { out[i].msg_hdr.msg_iov = &parts[i]; out[i].msg_hdr.msg_iovlen = 1; }
    for (int i = 0; i < 3; i++) {
        room[i] = (struct iovec){got[i], 16};
        in[i].msg_hdr = (struct msghdr){.msg_name = &from, .msg_namelen = sizeof from, .msg_iov = &room[i], .msg_iovlen = 1};
    }
    CHECK(sendmmsg(c, out, 2, 0) == 2 && out[0].msg_len == 3 && out[1].msg_len == 5);
    CHECK(recvmmsg(s, in, 3, MSG_WAITFORONE, 0) == 2 && in[0].msg_len == 3 && in[1].msg_len == 5);
    CHECK(!memcmp(got[0], "one", 3) && !memcmp(got[1], "three", 5) && in[1].msg_hdr.msg_namelen == sizeof from);
    CHECK(recvmmsg(s, in, 3, MSG_DONTWAIT, 0) == -1 && errno == EAGAIN);
    close(s);
    close(c);
}

static void own_address(void)
{
    /* Which one is it? No packet is sent for this. */
    int c = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in out = at("192.0.2.1", 9);
    char ip[32];
    CHECK(connect(c, (void *)&out, sizeof out) == 0);
    struct sockaddr_in own = name(c, 0);
    inet_ntop(AF_INET, &own.sin_addr, ip, sizeof ip);
    close(c);
    printf("  %s\n", ip);
    int wide = opened(SOCK_STREAM, "0.0.0.0", 7006), local = opened(SOCK_STREAM, "127.0.0.1", 7007);
    CHECK((c = connected(ip, 7006)) >= 0 && is(name(c, 1), ip, 7006));
    close(c);
    CHECK(connected(ip, 7007) < 0 && errno == ECONNREFUSED);
    close(wide);
    close(local);
}

static void localhost(void)
{
    struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(7006), .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    int s = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(sendto(s, "x", 1, MSG_FASTOPEN | MSG_NOSIGNAL, (struct sockaddr *)&to, sizeof to) == -1 && errno == EOPNOTSUPP);
    close(s);
    struct addrinfo hint = { .ai_family = AF_INET, .ai_socktype = SOCK_STREAM }, *r = 0;
    CHECK(getaddrinfo("localhost", "80", &hint, &r) == 0 && r && is(*(struct sockaddr_in *)r->ai_addr, "127.0.0.1", 80));
}

int main(void)
{
    setvbuf(stdout, 0, _IOLBF, 0);
    signal(SIGPIPE, SIG_IGN);
    alarm(50);
    RUN(tcp());
    RUN(quick_and_large());
    RUN(taken());
    RUN(udp());
    RUN(own_address());
    RUN(localhost());
    if (failures) printf("nettest: %d FAILED\n", failures); else printf("nettest: ALL OK\n");
    return failures != 0;
}
