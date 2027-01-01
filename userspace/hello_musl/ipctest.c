/* ipctest: programs that talk to each other. Unix sockets with descriptor
 * passing, epoll, eventfd, timerfd, poll, memfd and shared memory, as
 * Wayland and the processes of a browser use them. A Linux program: it should
 * pass there as well. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/timerfd.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int failures;

static void check(int ok, const char *what, int line)
{
    if (ok) return;
    failures++;
    printf("  FAILED line %d: %s (errno %d)\n", line, what, errno);
}
#define CHECK(x) check(!!(x), #x, __LINE__)
#define FAILS(x, e) do { errno = 0; long r_ = (long)(x); check(r_ == -1 && errno == (e), #x " fails with " #e, __LINE__); } while (0)

static long now_ms(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static void nap(int ms) { usleep(ms * 1000); }

static void done(pid_t child)
{
    int status = -1;
    CHECK(waitpid(child, &status, 0) == child);
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

/* Send one byte string with descriptors. */
static ssize_t send_fds(int s, const char *text, const int *fds, int n)
{
    char control[CMSG_SPACE(sizeof(int) * 8)] = {0};
    struct iovec part = { (void *)text, strlen(text) };
    struct msghdr m = { .msg_iov = &part, .msg_iovlen = 1, .msg_control = control,
                        .msg_controllen = CMSG_SPACE(sizeof(int) * n) };
    struct cmsghdr *c = CMSG_FIRSTHDR(&m);
    c->cmsg_level = SOL_SOCKET;
    c->cmsg_type = SCM_RIGHTS;
    c->cmsg_len = CMSG_LEN(sizeof(int) * n);
    memcpy(CMSG_DATA(c), fds, sizeof(int) * n);
    return sendmsg(s, &m, 0);
}

static ssize_t recv_fds(int s, char *text, size_t size, int *fds, int room, int *n, int flags, int *mflags)
{
    char control[CMSG_SPACE(sizeof(int) * 8)];
    struct iovec part = { text, size };
    struct msghdr m = { .msg_iov = &part, .msg_iovlen = 1, .msg_control = control,
                        .msg_controllen = room ? CMSG_LEN(sizeof(int) * room) : 0 };
    ssize_t r = recvmsg(s, &m, flags);
    *n = 0;
    if (r < 0) return r;
    for (struct cmsghdr *c = CMSG_FIRSTHDR(&m); c; c = CMSG_NXTHDR(&m, c)) {
        if (c->cmsg_level != SOL_SOCKET || c->cmsg_type != SCM_RIGHTS) continue;
        *n = (c->cmsg_len - CMSG_LEN(0)) / sizeof(int);
        memcpy(fds, CMSG_DATA(c), *n * sizeof(int));
    }
    if (mflags) *mflags = m.msg_flags;
    return r;
}

static void descriptors(const char *self)
{
    int p[2];
    CHECK(pipe2(p, O_CLOEXEC | O_NONBLOCK) == 0);
    CHECK(fcntl(p[0], F_GETFD) == FD_CLOEXEC);
    CHECK(fcntl(p[0], F_GETFL) == (O_RDONLY | O_NONBLOCK));
    CHECK(fcntl(p[1], F_GETFL) == (O_WRONLY | O_NONBLOCK));
    char c;
    FAILS(read(p[0], &c, 1), EAGAIN);
    int d = fcntl(p[1], F_DUPFD, 40);
    CHECK(d == 40 && fcntl(d, F_GETFD) == 0);
    int e = fcntl(p[1], F_DUPFD_CLOEXEC, 40);
    CHECK(e == 41 && fcntl(e, F_GETFD) == FD_CLOEXEC);
    CHECK(dup3(p[1], 50, O_CLOEXEC) == 50 && fcntl(50, F_GETFD) == FD_CLOEXEC);
    FAILS(dup3(p[1], p[1], 0), EINVAL);
    CHECK(fcntl(50, F_SETFD, 0) == 0 && fcntl(50, F_GETFD) == 0);
    close(50); close(e);
    FAILS(fcntl(50, F_GETFD), EBADF);
    CHECK(!isatty(p[0]) && errno == ENOTTY);

    /* Only descriptors that are not close-on-exec survive exec. */
    CHECK(fcntl(p[0], F_SETFL, 0) == 0);
    pid_t child = fork();
    if (child == 0) {
        char a[12], b[12];
        snprintf(a, sizeof a, "%d", d);
        snprintf(b, sizeof b, "%d", p[1]);
        execl(self, self, "inherit", a, b, (char *)0);
        _exit(9);
    }
    char text[8] = "";
    CHECK(read(p[0], text, sizeof text) == 5 && !strcmp(text, "kept"));
    done(child);
    close(d); close(p[1]);
    CHECK(read(p[0], text, 1) == 0);
    close(p[0]);

    /* The position belongs to the open file, not to the descriptor. */
    int f = open("/tmp/ipctest.txt", O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(f >= 0);
    int g = dup(f);
    CHECK(write(f, "abc", 3) == 3 && write(g, "def", 3) == 3);
    child = fork();
    if (child == 0) _exit(write(f, "ghi", 3) != 3);
    done(child);
    CHECK(lseek(g, 0, SEEK_CUR) == 9);
    char all[10] = "";
    CHECK(pread(f, all, 9, 0) == 9 && !strcmp(all, "abcdefghi"));
    close(f); close(g);
    unlink("/tmp/ipctest.txt");
}

static int inherit(char **argv)
{
    int kept = atoi(argv[2]), closed = atoi(argv[3]);
    if (fcntl(closed, F_GETFD) != -1 || errno != EBADF) return 1;
    return write(kept, "kept", 5) != 5;
}

static void pairs(void)
{
    int s[2], type = 0;
    socklen_t len = sizeof type;
    CHECK(socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, s) == 0);
    CHECK(fcntl(s[0], F_GETFD) == FD_CLOEXEC && fcntl(s[0], F_GETFL) == O_RDWR);
    CHECK(getsockopt(s[0], SOL_SOCKET, SO_TYPE, &type, &len) == 0 && type == SOCK_STREAM);
    struct stat st;
    CHECK(fstat(s[0], &st) == 0 && S_ISSOCK(st.st_mode));

    /* A stream: the pieces run together. */
    char b[64] = "";
    CHECK(write(s[0], "one ", 4) == 4 && send(s[0], "two", 3, 0) == 3);
    int n = 0;
    CHECK(ioctl(s[1], FIONREAD, &n) == 0 && n == 7);
    CHECK(recv(s[1], b, sizeof b, MSG_PEEK) == 7);
    CHECK(read(s[1], b, 2) == 2 && read(s[1], b + 2, sizeof b - 2) == 5 && !strcmp(b, "one two"));
    FAILS(recv(s[1], b, 1, MSG_DONTWAIT), EAGAIN);
    struct iovec out[2] = { { "ab", 2 }, { "cde", 3 } }, in[2] = { { b, 4 }, { b + 10, 4 } };
    CHECK(writev(s[1], out, 2) == 5 && readv(s[0], in, 2) == 5 && !memcmp(b, "abcd", 4) && b[10] == 'e');

    /* Time limit */
    struct timeval limit = { 0, 50000 };
    CHECK(setsockopt(s[0], SOL_SOCKET, SO_RCVTIMEO, &limit, sizeof limit) == 0);
    long t = now_ms();
    FAILS(read(s[0], b, 1), EAGAIN);
    t = now_ms() - t;
    CHECK(t >= 40 && t < 500);

    /* Half close, then the end. */
    CHECK(shutdown(s[0], SHUT_WR) == 0 && read(s[1], b, 1) == 0);
    FAILS(send(s[0], "x", 1, MSG_NOSIGNAL), EPIPE);
    CHECK(write(s[1], "back", 4) == 4 && read(s[0], b, 9) == 4);
    close(s[0]);
    struct pollfd p = { s[1], POLLIN | POLLOUT, 0 };
    CHECK(poll(&p, 1, -1) == 1 && (p.revents & POLLHUP));
    FAILS(send(s[1], "x", 1, MSG_NOSIGNAL), EPIPE);
    close(s[1]);

    /* Packets keep their borders. */
    CHECK(socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_NONBLOCK, 0, s) == 0);
    FAILS(read(s[0], b, 1), EAGAIN);
    CHECK(send(s[0], "first", 5, 0) == 5 && send(s[0], "2nd", 3, 0) == 3);
    CHECK(recv(s[1], b, 2, MSG_TRUNC) == 5 && recv(s[1], b, sizeof b, 0) == 3 && !memcmp(b, "2nd", 3));
    close(s[0]);
    CHECK(read(s[1], b, 1) == 0);
    close(s[1]);
}

enum { BIG = 3 << 20 };

static void *drain(void *arg)
{
    char *buf = malloc(50000);
    unsigned long sum = 0, total = 0;
    for (;;) {
        ssize_t n = read(*(int *)arg, buf, 50000);
        if (n <= 0) break;
        for (ssize_t i = 0; i < n; i++) sum += (unsigned char)buf[i] * (total++ % 251 + 1);
    }
    free(buf);
    return (void *)(total == BIG ? sum : 0);
}

/* One write of much more than fits: it returns when all of it is sent. */
static void big_write(void)
{
    int s[2];
    pthread_t reader;
    unsigned char *data = malloc(BIG);
    unsigned long sum = 0;
    void *got;
    for (int i = 0; i < BIG; i++) { data[i] = i * 7 + i / 1000; sum += data[i] * (i % 251 + 1ul); }
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0);
    CHECK(pthread_create(&reader, 0, drain, &s[1]) == 0);
    CHECK(write(s[0], data, BIG) == BIG);
    close(s[0]);
    pthread_join(reader, &got);
    CHECK((unsigned long)got == sum);
    close(s[1]);
    free(data);
}

/* The same with a pipe, which a program may not check: a byte got lost that way. */
static void *drain_slowly(void *fd)
{
    static unsigned char b[10000];
    unsigned long sum = 0, at = 0;
    ssize_t n;
    usleep(100000);
    while ((n = read(*(int *)fd, b, at % 3 ? sizeof b : 777)) > 0)
        for (ssize_t i = 0; i < n; i++, at++) sum += b[i] * (at % 251 + 1ul);
    return (void *)sum;
}

static void on_alarm(int s) { (void)s; }

static void big_pipe(void)
{
    int p[2];
    pthread_t reader;
    enum { SIZE = 300001 };
    unsigned char *data = malloc(SIZE);
    unsigned long sum = 0;
    void *got;
    for (int i = 0; i < SIZE; i++) { data[i] = i * 7 + i / 1000; sum += data[i] * (i % 251 + 1ul); }
    CHECK(pipe(p) == 0 && pthread_create(&reader, 0, drain_slowly, &p[0]) == 0);
    struct iovec parts[3] = { { data + 100000, 5 }, { data + 100005, 99995 }, { data + 200000, SIZE - 200000 } };
    CHECK(write(p[1], data, 100000) == 100000);
    CHECK(writev(p[1], parts, 3) == SIZE - 100000);
    close(p[1]);
    pthread_join(reader, &got);
    CHECK((unsigned long)got == sum);
    close(p[0]);

    /* A signal ends the wait: the call says how much it wrote. */
    struct sigaction act = { .sa_handler = on_alarm, .sa_flags = SA_RESTART }, old;
    struct itimerval soon = { { 0, 0 }, { 0, 200000 } };
    CHECK(pipe(p) == 0 && sigaction(SIGALRM, &act, &old) == 0 && setitimer(ITIMER_REAL, &soon, 0) == 0);
    ssize_t part = write(p[1], data, SIZE);
    CHECK(part > 4096 && part < SIZE);
    /* Without waiting: as much as fits, but a small one all or not at all. */
    CHECK(fcntl(p[1], F_SETFL, O_NONBLOCK) == 0);
    FAILS(write(p[1], data, SIZE), EAGAIN);
    CHECK(read(p[0], data, 100) == 100);
    FAILS(write(p[1], data, 101), EAGAIN);
    CHECK(write(p[1], data, SIZE) == 100);
    sigaction(SIGALRM, &old, 0);
    close(p[0]); close(p[1]);
    free(data);
}

static void passing(void)
{
    int s[2], p[2], fds[8], n, flags;
    char b[32] = "";
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0);
    pid_t child = fork();
    if (child == 0) {
        /* Gets the write end of a pipe that is made after the fork. */
        close(s[0]);
        if (recv_fds(s[1], b, sizeof b, fds, 8, &n, MSG_CMSG_CLOEXEC, 0) != 4 || n != 2) _exit(1);
        if (fcntl(fds[0], F_GETFD) != FD_CLOEXEC) _exit(2);
        if (write(fds[0], "hello", 5) != 5) _exit(3);
        if (write(fds[1], "socket", 6) != 6) _exit(4);
        _exit(0);
    }
    close(s[1]);
    int t[2];
    CHECK(pipe(p) == 0 && socketpair(AF_UNIX, SOCK_STREAM, 0, t) == 0);
    int both[2] = { p[1], t[1] };
    CHECK(send_fds(s[0], "take", both, 2) == 4);
    close(p[1]); close(t[1]);
    CHECK(read(p[0], b, sizeof b) == 5 && !memcmp(b, "hello", 5));
    CHECK(read(t[0], b, sizeof b) == 6);
    done(child);
    CHECK(read(p[0], b, 1) == 0); /* the last write end went with the child */
    close(p[0]); close(t[0]); close(s[0]);

    /* A stream stops at a message with descriptors; what does not fit into the
     * control buffer is closed. */
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0 && pipe(p) == 0);
    int three[3] = { p[1], p[1], p[1] };
    CHECK(send(s[0], "ab", 2, 0) == 2 && send_fds(s[0], "cd", three, 3) == 2 && send(s[0], "ef", 2, 0) == 2);
    close(p[1]);
    CHECK(recv_fds(s[1], b, sizeof b, fds, 1, &n, 0, &flags) == 4 && n == 1 && (flags & MSG_CTRUNC));
    CHECK(read(s[1], b, sizeof b) == 2 && b[0] == 'e');
    close(fds[0]);
    CHECK(read(p[0], b, 1) == 0);
    close(p[0]);

    /* Descriptors in a message that nobody reads are closed with the socket. */
    CHECK(pipe(p) == 0 && send_fds(s[0], "x", &p[1], 1) == 1);
    close(p[1]); close(s[0]);
    struct pollfd open = { p[0], POLLIN, 0 };
    CHECK(poll(&open, 1, 0) == 0);
    close(s[1]);
    CHECK(read(p[0], b, 1) == 0);
    close(p[0]);
    FAILS(send_fds(1000, "x", &n, 1), EBADF);
}

static socklen_t address(struct sockaddr_un *a, const char *name)
{
    memset(a, 0, sizeof *a);
    a->sun_family = AF_UNIX;
    if (name[0] == '@') {
        memcpy(a->sun_path + 1, name + 1, strlen(name) - 1);
        return offsetof(struct sockaddr_un, sun_path) + strlen(name);
    }
    strcpy(a->sun_path, name);
    return sizeof *a;
}

static void served(const char *name, int type)
{
    struct sockaddr_un a, b;
    socklen_t len = address(&a, name), blen;
    int l = socket(AF_UNIX, type, 0), c, s;
    unlink(name);
    c = socket(AF_UNIX, type, 0);
    FAILS(connect(c, (void *)&a, len), name[0] == '@' ? ECONNREFUSED : ENOENT);
    CHECK(bind(l, (void *)&a, len) == 0);
    FAILS(connect(c, (void *)&a, len), ECONNREFUSED); /* not listening yet */
    CHECK(listen(l, 4) == 0);
    int again = socket(AF_UNIX, type, 0);
    FAILS(bind(again, (void *)&a, len), EADDRINUSE);
    close(again);
    struct stat st;
    if (name[0] != '@') CHECK(stat(name, &st) == 0 && S_ISSOCK(st.st_mode));

    pid_t child = fork();
    if (child == 0) {
        char t[16];
        nap(30);
        if (connect(c, (void *)&a, len)) _exit(1);
        if (write(c, "ping", 4) != 4) _exit(2);
        if (read(c, t, sizeof t) != 4 || memcmp(t, "pong", 4)) _exit(3);
        _exit(read(c, t, 1) != 0);
    }
    close(c);
    blen = sizeof b;
    s = accept4(l, (void *)&b, &blen, SOCK_CLOEXEC); /* waits */
    CHECK(s >= 0 && blen == 2 && fcntl(s, F_GETFD) == FD_CLOEXEC);
    struct ucred who;
    socklen_t wlen = sizeof who;
    CHECK(getsockopt(s, SOL_SOCKET, SO_PEERCRED, &who, &wlen) == 0 && who.pid == child && who.uid == getuid());
    blen = sizeof b;
    CHECK(getsockname(s, (void *)&b, &blen) == 0 && !memcmp(a.sun_path, b.sun_path, strlen(name)));
    char t[16];
    CHECK(read(s, t, sizeof t) == 4 && write(s, "pong", 4) == 4);
    close(s);
    done(child);
    CHECK(fcntl(l, F_SETFL, O_NONBLOCK) == 0);
    FAILS(accept(l, 0, 0), EAGAIN);
    close(l);
    c = socket(AF_UNIX, type, 0);
    FAILS(connect(c, (void *)&a, len), ECONNREFUSED); /* the file is still there */
    close(c);
    if (name[0] != '@') CHECK(unlink(name) == 0 && stat(name, &st) == -1);
}

static void datagrams(void)
{
    struct sockaddr_un a, b, from;
    socklen_t alen = address(&a, "@ipctest-a"), blen = address(&b, "@ipctest-b"), flen = sizeof from;
    int x = socket(AF_UNIX, SOCK_DGRAM, 0), y = socket(AF_UNIX, SOCK_DGRAM, 0);
    CHECK(bind(x, (void *)&a, alen) == 0 && bind(y, (void *)&b, blen) == 0);
    CHECK(sendto(x, "hey", 3, 0, (void *)&b, blen) == 3);
    char t[8];
    CHECK(recvfrom(y, t, sizeof t, 0, (void *)&from, &flen) == 3);
    CHECK(flen == alen && !memcmp(&from, &a, alen));
    CHECK(connect(y, (void *)&from, flen) == 0 && send(y, "yo", 2, 0) == 2 && read(x, t, 8) == 2);
    FAILS(send(x, "?", 1, 0), ENOTCONN);

    /* Credentials with each message */
    int on = 1;
    char control[CMSG_SPACE(sizeof(struct ucred))];
    struct iovec part = { t, sizeof t };
    struct msghdr m = { .msg_iov = &part, .msg_iovlen = 1, .msg_control = control, .msg_controllen = sizeof control };
    CHECK(setsockopt(x, SOL_SOCKET, SO_PASSCRED, &on, sizeof on) == 0 && send(y, "id", 2, 0) == 2);
    CHECK(recvmsg(x, &m, 0) == 2);
    struct cmsghdr *c = CMSG_FIRSTHDR(&m);
    CHECK(c && c->cmsg_type == SCM_CREDENTIALS && ((struct ucred *)CMSG_DATA(c))->pid == getpid());
    close(x); close(y);
}

static void *write_later(void *arg)
{
    nap(40);
    eventfd_write(*(int *)arg, 5);
    return 0;
}

static void events(void)
{
    eventfd_t v;
    int e = eventfd(3, EFD_NONBLOCK | EFD_CLOEXEC);
    CHECK(eventfd_write(e, 4) == 0 && eventfd_read(e, &v) == 0 && v == 7);
    FAILS(eventfd_read(e, &v), EAGAIN);
    close(e);
    e = eventfd(2, EFD_SEMAPHORE);
    CHECK(eventfd_read(e, &v) == 0 && v == 1 && eventfd_read(e, &v) == 0 && v == 1);
    pthread_t t;
    pthread_create(&t, 0, write_later, &e);
    CHECK(eventfd_read(e, &v) == 0 && v == 1); /* waits for the thread */
    pthread_join(t, 0);
    close(e);
}

static void timers(void)
{
    int f = timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC);
    struct itimerspec set = { { 0, 20000000 }, { 0, 30000000 } }, got;
    uint64_t n = 0;
    CHECK(f >= 0);
    struct pollfd p = { f, POLLIN, 0 };
    CHECK(poll(&p, 1, 0) == 0);
    long t = now_ms();
    CHECK(timerfd_settime(f, 0, &set, 0) == 0);
    CHECK(read(f, &n, 8) == 8 && n >= 1);
    t = now_ms() - t;
    CHECK(t >= 30 && t < 500);
    CHECK(timerfd_gettime(f, &got) == 0 && got.it_interval.tv_nsec == 20000000 && got.it_value.tv_nsec <= 20000000);
    nap(100);
    CHECK(read(f, &n, 8) == 8 && n >= 3);
    memset(&set, 0, sizeof set);
    CHECK(timerfd_settime(f, 0, &set, 0) == 0 && poll(&p, 1, 60) == 0);
    /* A time that is past, on the clock for the time of day */
    close(f);
    f = timerfd_create(CLOCK_REALTIME, TFD_NONBLOCK);
    FAILS(read(f, &n, 8), EAGAIN);
    set.it_value.tv_sec = time(0) - 5;
    CHECK(timerfd_settime(f, TFD_TIMER_ABSTIME, &set, 0) == 0 && read(f, &n, 8) == 8 && n == 1);
    close(f);
}

static void waiting(void)
{
    int s[2], q[2];
    struct pollfd p[3];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0 && pipe(q) == 0);
    p[0] = (struct pollfd){ s[0], POLLIN, 0 };
    p[1] = (struct pollfd){ q[0], POLLIN, 0 };
    p[2] = (struct pollfd){ -1, POLLIN, 0 };
    long t = now_ms();
    CHECK(poll(p, 3, 60) == 0);
    t = now_ms() - t;
    CHECK(t >= 55 && t < 500);
    /* No time limit: it must not return before there is something. */
    pid_t child = fork();
    if (child == 0) { nap(150); _exit(write(q[1], "x", 1) != 1); }
    t = now_ms();
    CHECK(poll(p, 3, -1) == 1 && p[0].revents == 0 && p[1].revents == POLLIN);
    CHECK(now_ms() - t >= 100);
    done(child);
    p[0].fd = 99;
    CHECK(poll(p, 1, -1) == 1 && p[0].revents == POLLNVAL);

    fd_set r, w;
    FD_ZERO(&r); FD_ZERO(&w);
    FD_SET(s[0], &r); FD_SET(q[0], &r); FD_SET(s[0], &w);
    CHECK(select(64, &r, &w, 0, 0) == 2 && !FD_ISSET(s[0], &r) && FD_ISSET(q[0], &r) && FD_ISSET(s[0], &w));
    FD_ZERO(&r); FD_SET(s[0], &r);
    struct timeval limit = { 0, 40000 };
    t = now_ms();
    CHECK(select(s[0] + 1, &r, 0, 0, &limit) == 0 && !FD_ISSET(s[0], &r) && now_ms() - t >= 35);
    close(s[0]); close(s[1]); close(q[0]); close(q[1]);
}

static int one_event(int e, int ms, uint32_t *bits)
{
    struct epoll_event got[4];
    int n = epoll_wait(e, got, 4, ms);
    *bits = n > 0 ? got[0].events : 0;
    return n;
}

static void epolls(void)
{
    int e = epoll_create1(EPOLL_CLOEXEC), s[2];
    uint32_t bits;
    char b[8];
    CHECK(e >= 0 && socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0, s) == 0);
    struct epoll_event ev = { .events = EPOLLIN, .data.u64 = 0x1122334455667788 }, got[4];
    CHECK(epoll_ctl(e, EPOLL_CTL_ADD, s[0], &ev) == 0);
    FAILS(epoll_ctl(e, EPOLL_CTL_ADD, s[0], &ev), EEXIST);
    FAILS(epoll_ctl(e, EPOLL_CTL_MOD, s[1], &ev), ENOENT);
    FAILS(epoll_ctl(e, EPOLL_CTL_ADD, e, &ev), EINVAL);
    long t = now_ms();
    CHECK(epoll_wait(e, got, 4, 50) == 0 && now_ms() - t >= 45);
    write(s[1], "ab", 2);
    CHECK(epoll_wait(e, got, 4, -1) == 1 && got[0].events == EPOLLIN && got[0].data.u64 == 0x1122334455667788);
    CHECK(one_event(e, 0, &bits) == 1); /* still there */

    /* Edge-triggered: once for each arrival */
    ev.events = EPOLLIN | EPOLLET;
    CHECK(epoll_ctl(e, EPOLL_CTL_MOD, s[0], &ev) == 0);
    CHECK(one_event(e, 0, &bits) == 1 && one_event(e, 0, &bits) == 0);
    write(s[1], "c", 1);
    CHECK(one_event(e, 0, &bits) == 1 && one_event(e, 0, &bits) == 0);
    CHECK(read(s[0], b, 8) == 3);

    /* Once only */
    ev.events = EPOLLOUT | EPOLLONESHOT;
    CHECK(epoll_ctl(e, EPOLL_CTL_MOD, s[0], &ev) == 0);
    CHECK(one_event(e, 0, &bits) == 1 && bits == EPOLLOUT && one_event(e, 0, &bits) == 0);
    ev.events = EPOLLIN | EPOLLRDHUP;
    CHECK(epoll_ctl(e, EPOLL_CTL_MOD, s[0], &ev) == 0);

    /* A set in a set, and an eventfd that another process writes */
    int outer = epoll_create1(0), n = eventfd(0, 0);
    ev.events = EPOLLIN;
    CHECK(epoll_ctl(outer, EPOLL_CTL_ADD, e, &ev) == 0);
    FAILS(epoll_ctl(e, EPOLL_CTL_ADD, outer, &ev), ELOOP);
    CHECK(epoll_ctl(e, EPOLL_CTL_ADD, n, &ev) == 0 && one_event(outer, 0, &bits) == 0);
    pid_t child = fork();
    if (child == 0) { nap(40); _exit(eventfd_write(n, 1)); }
    CHECK(one_event(outer, 3000, &bits) == 1 && bits == EPOLLIN && one_event(e, 0, &bits) == 1);
    done(child);

    /* A closed descriptor is no longer watched. */
    close(n);
    CHECK(one_event(e, 0, &bits) == 0);
    close(s[1]);
    CHECK(one_event(e, -1, &bits) == 1 && bits == (EPOLLIN | EPOLLRDHUP | EPOLLHUP));
    CHECK(epoll_ctl(e, EPOLL_CTL_DEL, s[0], 0) == 0 && one_event(e, 0, &bits) == 0);
    int f = open("/tmp/ipctest.epoll", O_RDWR | O_CREAT, 0600);
    FAILS(epoll_ctl(e, EPOLL_CTL_ADD, f, &ev), EPERM);
    close(f); unlink("/tmp/ipctest.epoll");
    close(s[0]); close(e); close(outer);
}

struct shared { pthread_mutex_t lock; pthread_cond_t cond; int turn, count; };

static void memory(void)
{
    /* As Wayland does it: a file in memory, its descriptor sent to another
     * process, and both see the same pixels. */
    enum { SIZE = 300000 };
    int f = memfd_create("pixels", MFD_CLOEXEC | MFD_ALLOW_SEALING), s[2], got, n;
    char b[16] = "";
    CHECK(f >= 0 && ftruncate(f, SIZE) == 0);
    struct stat st;
    CHECK(fstat(f, &st) == 0 && st.st_size == SIZE && S_ISREG(st.st_mode));
    unsigned char *m = mmap(0, SIZE, PROT_READ | PROT_WRITE, MAP_SHARED, f, 0);
    CHECK(m != MAP_FAILED && m[0] == 0 && m[SIZE - 1] == 0);
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0);
    pid_t child = fork();
    if (child == 0) {
        close(s[0]); close(f);
        munmap(m, SIZE);
        if (recv_fds(s[1], b, 8, &got, 1, &n, 0, 0) != 1 || n != 1) _exit(1);
        unsigned char *k = mmap(0, SIZE, PROT_READ | PROT_WRITE, MAP_SHARED, got, 0);
        if (k == MAP_FAILED || k[1234] != 77) _exit(2);
        for (int i = 0; i < SIZE; i++) k[i] = i;
        _exit(write(s[1], "!", 1) != 1);
    }
    m[1234] = 77;
    CHECK(send_fds(s[0], "f", &f, 1) == 1 && read(s[0], b, 1) == 1);
    int same = 1;
    for (int i = 0; i < SIZE; i++) same &= m[i] == (unsigned char)i;
    CHECK(same);
    done(child);
    close(s[0]); close(s[1]);

    /* The same bytes through read and write, and a private copy */
    CHECK(pread(f, b, 3, 4095) == 3 && (unsigned char)b[0] == 0xFF && b[1] == 0 && b[2] == 1);
    CHECK(pwrite(f, "zz", 2, 5000) == 2 && m[5000] == 'z');
    unsigned char *copy = mmap(0, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE, f, 0);
    CHECK(copy != MAP_FAILED && copy[5000] == 'z');
    copy[5000] = 'c';
    CHECK(m[5000] == 'z');
    munmap(copy, 8192);
    CHECK(ftruncate(f, 10) == 0 && ftruncate(f, 8192) == 0 && pread(f, b, 2, 9) == 2 && b[0] == 9 && b[1] == 0);

    CHECK(fcntl(f, F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_SEAL) == 0);
    CHECK(fcntl(f, F_GET_SEALS) == (F_SEAL_SHRINK | F_SEAL_SEAL));
    FAILS(ftruncate(f, 1), EPERM);
    CHECK(lseek(f, 0, SEEK_END) == 8192 && write(f, "end", 3) == 3 && lseek(f, 0, SEEK_CUR) == 8195);
    close(f);
    munmap(m, SIZE);

    /* The same with a name, which is gone for others once it is removed */
    int one = shm_open("/ipctest", O_CREAT | O_EXCL | O_RDWR, 0600), two = shm_open("/ipctest", O_RDWR, 0);
    CHECK(one >= 0 && two >= 0 && ftruncate(one, 5000) == 0);
    CHECK(stat("/dev/shm/ipctest", &st) == 0 && st.st_size == 5000 && S_ISREG(st.st_mode));
    FAILS(shm_open("/ipctest", O_CREAT | O_EXCL | O_RDWR, 0600), EEXIST);
    unsigned char *p1 = mmap(0, 5000, PROT_READ | PROT_WRITE, MAP_SHARED, one, 0), *p2 = mmap(0, 5000, PROT_READ, MAP_SHARED, two, 0);
    CHECK(p1 != MAP_FAILED && p2 != MAP_FAILED);
    p1[4999] = 42;
    CHECK(p2[4999] == 42 && shm_unlink("/ipctest") == 0);
    FAILS(shm_unlink("/ipctest"), ENOENT);
    FAILS(shm_open("/ipctest", O_RDWR, 0), ENOENT);
    close(one); close(two);
    CHECK(p2[4999] == 42);
    munmap(p1, 5000); munmap(p2, 5000);

    /* Anonymous shared memory, with a lock and a condition for two processes */
    struct shared *h = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    pthread_mutexattr_t ma;
    pthread_condattr_t ca;
    pthread_mutexattr_init(&ma); pthread_mutexattr_setpshared(&ma, PTHREAD_PROCESS_SHARED);
    pthread_condattr_init(&ca); pthread_condattr_setpshared(&ca, PTHREAD_PROCESS_SHARED);
    pthread_mutex_init(&h->lock, &ma); pthread_cond_init(&h->cond, &ca);
    child = fork();
    for (int i = 0, me = child == 0; i < 200; i++) {
        pthread_mutex_lock(&h->lock);
        while (h->turn != me) pthread_cond_wait(&h->cond, &h->lock);
        h->count++;
        h->turn = !me;
        pthread_cond_signal(&h->cond);
        pthread_mutex_unlock(&h->lock);
    }
    if (child == 0) _exit(0);
    done(child);
    CHECK(h->count == 400);
    munmap(h, 4096);
}

/* Mistakes of the program are answered, not suffered. */
static void mistakes(void)
{
    /* Linux's numbers must not reach OxideOS's own calls: pidfd_open (434)
       has the number of the one that installs the system on a disk. */
    for (int n = 400; n < 452; n++)
        if (n != 436 /* close_range */ && n != 439 /* faccessat2 */) FAILS(syscall(n, 0, 0, 0), ENOSYS);
    char *kernel = (char *)0xffff800000100000, *none = (char *)0x7ffffff00000, c;
    int s[2], e = epoll_create1(0);
    struct msghdr m = { .msg_iov = (void *)none, .msg_iovlen = 1 };
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0);
    FAILS(syscall(SYS_write, s[0], kernel, 8), EFAULT);
    FAILS(syscall(SYS_write, s[0], none, 8), EFAULT);
    CHECK(write(s[0], "abc", 3) == 3);
    FAILS(syscall(SYS_read, s[1], kernel, 8), EFAULT);
    FAILS(syscall(SYS_recvmsg, s[1], none, 0), EFAULT);
    FAILS(syscall(SYS_recvmsg, s[1], &m, 0), EFAULT);
    FAILS(syscall(SYS_sendmsg, s[1], &m, 0), EFAULT);
    struct timespec now = { 0, 0 };
    FAILS(syscall(SYS_ppoll, kernel, 3, &now, NULL, 8), EFAULT);
    FAILS(syscall(SYS_epoll_pwait, e, kernel, 4, 0, NULL, 8), EFAULT);
#ifndef __aarch64__
    FAILS(syscall(SYS_poll, kernel, 3, 0), EFAULT);
    FAILS(syscall(SYS_epoll_wait, e, kernel, 4, 0), EFAULT);
#endif
    FAILS(syscall(SYS_epoll_ctl, e, EPOLL_CTL_ADD, s[0], none), EFAULT);
    FAILS(syscall(SYS_bind, s[0], none, 20), EFAULT);
    FAILS(syscall(SYS_socketpair, AF_UNIX, SOCK_STREAM, 0, kernel), EFAULT);
    FAILS(syscall(SYS_getsockopt, s[0], SOL_SOCKET, SO_TYPE, kernel, kernel), EFAULT);
    FAILS(epoll_wait(s[0], (void *)&m, 1, 0), EINVAL);
    FAILS(send(e, "x", 1, 0), ENOTSOCK);
    FAILS(read(e, &c, 1), EINVAL);
    FAILS(ftruncate(s[0], 5), EINVAL);
    CHECK(read(s[1], &c, 1) == 1 && c == 'a'); /* nothing was lost */
    close(e); close(s[0]); close(s[1]);
}

/* A program that sends and never reads gets no further than its share. */
static void flood(void)
{
    static char block[65536];
    int s[50][2], n = 0;
    long total = 0;
    ssize_t r;
    while (n < 50 && socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0, s[n]) == 0) n++;
    CHECK(n == 50);
    for (int i = 0; i < n * 2; i++)
        while ((r = write(s[i / 2][i % 2], block, sizeof block)) > 0) total += r;
    CHECK(errno == EAGAIN && total > 4 << 20);
    for (int i = 0; i < n; i++) { close(s[i][0]); close(s[i][1]); }
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, s[0]) == 0 && write(s[0][0], block, 65536) == 65536);
    close(s[0][0]); close(s[0][1]);
}

/* A process that waits can be ended, and what it had is closed. */
static void killed(void)
{
    static const int signals[] = { SIGTERM, SIGKILL };
    for (int i = 0; i < 6; i++) {
        int s[2], status = 0;
        char c;
        CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0);
        pid_t child = fork();
        if (child == 0) {
            struct pollfd p = { s[1], POLLIN, 0 };
            int e = epoll_create1(0);
            struct epoll_event ev = { .events = EPOLLIN };
            close(s[0]);
            epoll_ctl(e, EPOLL_CTL_ADD, s[1], &ev);
            if (i / 2 == 0) poll(&p, 1, -1);
            if (i / 2 == 1) epoll_wait(e, &ev, 1, -1);
            read(s[1], &c, 1);
            _exit(0);
        }
        close(s[1]);
        nap(30);
        CHECK(kill(child, signals[i % 2]) == 0 && waitpid(child, &status, 0) == child);
        CHECK(WIFSIGNALED(status) && WTERMSIG(status) == signals[i % 2]);
        CHECK(read(s[0], &c, 1) == 0);
        close(s[0]);
    }
}

/* Answers must not wait for the next timer tick. */
static void speed(void)
{
    enum { ROUNDS = 2000 };
    int s[2];
    char c = 0;
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0);
    pid_t child = fork();
    if (child == 0) {
        close(s[0]);
        while (read(s[1], &c, 1) == 1) write(s[1], &c, 1);
        _exit(0);
    }
    close(s[1]);
    long t = now_ms();
    int ok = 1;
    for (int i = 0; i < ROUNDS; i++) ok &= write(s[0], &c, 1) == 1 && read(s[0], &c, 1) == 1;
    t = now_ms() - t;
    CHECK(ok && t < ROUNDS * 5);
    printf("  %d round trips in %ld ms\n", ROUNDS, t);
    close(s[0]);
    done(child);
}

int main(int argc, char **argv)
{
    if (argc == 4 && !strcmp(argv[1], "inherit")) return inherit(argv);
    setvbuf(stdout, 0, _IOLBF, 0);
#define RUN(call) do { printf("ipctest: %s\n", #call); call; } while (0)
    int rounds = argc == 2 ? atoi(argv[1]) : 1;
    while (rounds-- > 0) {
        RUN(descriptors("/proc/self/exe"));
        RUN(pairs());
        RUN(big_write());
        RUN(big_pipe());
        RUN(passing());
        RUN(served("/tmp/ipctest.sock", SOCK_STREAM));
        RUN(served("@ipctest", SOCK_SEQPACKET));
        RUN(datagrams());
        RUN(events());
        RUN(timers());
        RUN(waiting());
        RUN(epolls());
        RUN(memory());
        RUN(mistakes());
        RUN(flood());
        RUN(killed());
        RUN(speed());
    }
    if (failures) printf("ipctest: %d FAILED\n", failures);
    else printf("ipctest: ALL OK\n");
    return failures != 0;
}
