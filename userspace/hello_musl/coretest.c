/* coretest.c: what goes on at the same time on several processor cores must not get into
 * each other's way. On one core all of it must work as well.
 *
 * coretest          the tests; exits with the number of failed checks
 * coretest speed    does work on several cores take as long as on one? */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <poll.h>
#include <sys/auxv.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int failures;
#define CHECK(x) do { if (!(x)) { failures++; printf("coretest: line %d: %s (errno %d)\n", __LINE__, #x, errno); } } while (0)
#define RUN(x) do { long t = now_ms(); x; printf("coretest: %s, %ld ms\n", #x, now_ms() - t); fflush(stdout); } while (0)

static long now_ms(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static volatile int stop;
static void *spin(void *count) { while (!stop) if (count) ++*(volatile long *)count; return NULL; }

static void work(long rounds) { for (volatile long i = 0; i < rounds; i++) { } }

static long together(int programs, long rounds)
{
    long begun = now_ms();
    for (int i = 0; i < programs; i++) if (!fork()) { work(rounds); _exit(0); }
    while (wait(NULL) > 0) { }
    return now_ms() - begun;
}

static int speed(void)
{
    long cores = sysconf(_SC_NPROCESSORS_ONLN), rounds = 1000000;
    while (together(1, rounds) < 500) rounds *= 2;
    long one = together(1, rounds), all = together(cores, rounds);
    printf("coretest: %ld cores; one program %ld ms, %ld programs %ld ms\n", cores, one, cores, all);
    return all > one + one / 2;
}

/* ── Memory that changes under a running thread ── */
static volatile long *page;
static sigjmp_buf again;
static void refused(int s) { siglongjmp(again, s); }

static void *writer(void *unused)
{
    for (sigsetjmp(again, 1); !stop; ) ++page[7];
    return unused;
}

/* Once mprotect or munmap returns, nobody writes there any more. The memory is mapped twice,
 * to be able to look at it meanwhile. */
static void protect(void)
{
    pthread_t t;
    int fd = memfd_create("coretest", 0);
    CHECK(fd >= 0 && ftruncate(fd, 4096) == 0);
    page = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    volatile long *same = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    CHECK(page != MAP_FAILED && same != MAP_FAILED);
    signal(SIGSEGV, refused);
    signal(SIGBUS, refused);
    stop = 0;
    CHECK(!pthread_create(&t, NULL, writer, NULL));
    int changed = 0, moved = 0;
    for (int i = 0; i < 300; i++) {
        CHECK(!mprotect((void *)page, 4096, PROT_NONE));
        long seen = same[7];
        work(2000);
        changed += same[7] != seen;
        CHECK(!mprotect((void *)page, 4096, PROT_READ | PROT_WRITE));
        for (int k = 0; k < 1000 && same[7] == seen; k++) sched_yield();
        moved += same[7] != seen;
    }
    CHECK(changed == 0);
    CHECK(moved > 250);
    /* What was there goes to someone else, who must not get what the thread writes. */
    changed = 0;
    for (int i = 0; i < 200; i++) {
        CHECK(mmap((void *)page, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) == page);
        sched_yield();
        CHECK(!munmap((void *)page, 4096));
        CHECK(mmap((void *)page, 4096, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) == page);
        volatile long *other = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        other[1] = 1;
        work(1000);
        changed += other[7] != 0;
        munmap((void *)other, 4096);
    }
    CHECK(changed == 0);
    stop = 1;
    pthread_join(t, NULL);
    signal(SIGSEGV, SIG_DFL);
    signal(SIGBUS, SIG_DFL);
    munmap((void *)same, 4096);
    close(fd);
}

/* A child has the memory as it was at the fork, whatever threads do meanwhile. */
static void snapshots(void)
{
    static long counts[4][512] __attribute__((aligned(4096)));
    pthread_t t[4];
    stop = 0;
    for (int i = 0; i < 4; i++) pthread_create(&t[i], NULL, spin, &counts[i][0]);
    for (int n = 0; n < 40; n++) {
        pid_t pid = fork();
        if (!pid) {
            long then[4], bad = 0;
            for (int i = 0; i < 4; i++) then[i] = *(volatile long *)&counts[i][0];
            work(3000);
            for (int i = 0; i < 4; i++) bad += then[i] != *(volatile long *)&counts[i][0];
            _exit(bad);
        }
        int status = -1;
        CHECK(pid > 0 && waitpid(pid, &status, 0) == pid && status == 0);
    }
    stop = 1;
    for (int i = 0; i < 4; i++) pthread_join(t[i], NULL);
    for (int i = 0; i < 4; i++) CHECK(counts[i][0] > 0);
}

/* ── Programs that end while their threads are busy ── */
static void ends(void)
{
    for (int n = 0; n < 60; n++) {
        int ready[2], status = -1;
        CHECK(pipe(ready) == 0);
        pid_t pid = fork();
        if (!pid) {
            pthread_t t;
            for (int i = 0; i < 3; i++) pthread_create(&t, NULL, spin, NULL);
            (void)!write(ready[1], "x", 1);
            if (n % 3 == 0) _exit(7);
            if (n % 3 == 1) { execl("/bin/coretest", "coretest", "seven", NULL); _exit(1); }
            for (;;) { }
        }
        close(ready[1]);
        char c;
        CHECK(read(ready[0], &c, 1) == 1);
        close(ready[0]);
        if (n % 3 == 2) CHECK(kill(pid, SIGKILL) == 0);
        CHECK(waitpid(pid, &status, 0) == pid);
        CHECK(n % 3 == 2 ? WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL : WIFEXITED(status) && WEXITSTATUS(status) == 7);
    }
}

/* ── Signals ── */
static volatile sig_atomic_t signals;
static void count_signal(int s) { (void)s; signals++; }

/* One that makes no system calls hears of a signal at once. */
static void busy_ones(void)
{
    int fd[2];
    CHECK(pipe(fd) == 0);
    signal(SIGUSR1, count_signal);
    signals = 0;
    pid_t pid = fork();
    if (!pid) {
        (void)!write(fd[1], "x", 1);
        for (int seen = 0; seen < 20; ) if (signals != seen) { seen = signals; (void)!write(fd[1], "x", 1); }
        _exit(0);
    }
    char c;
    int status = -1;
    CHECK(read(fd[0], &c, 1) == 1);
    for (int i = 0; i < 20; i++) { kill(pid, SIGUSR1); CHECK(read(fd[0], &c, 1) == 1); }
    CHECK(waitpid(pid, &status, 0) == pid && status == 0);
    close(fd[0]);
    close(fd[1]);
}

/* A signal that comes just before a program begins to wait is not lost. */
static void ping_pong(void)
{
    sigset_t block, before;
    sigemptyset(&block);
    sigaddset(&block, SIGUSR1);
    sigprocmask(SIG_BLOCK, &block, &before);
    signal(SIGUSR1, count_signal);
    signals = 0;
    pid_t parent = getpid(), pid = fork();
    for (int i = 0; i < 1000; i++) {
        if (pid) kill(pid, SIGUSR1);
        while (signals <= i) sigsuspend(&before);
        if (!pid) kill(parent, SIGUSR1);
    }
    if (!pid) _exit(0);
    int status = -1;
    CHECK(waitpid(pid, &status, 0) == pid && status == 0);
    sigprocmask(SIG_SETMASK, &before, NULL);

    /* With an endless wait that only the signal interrupts. */
    struct sigaction act = { .sa_handler = count_signal };
    sigaction(SIGALRM, &act, NULL);
    int fd[2];
    char c;
    CHECK(pipe(fd) == 0);
    for (int i = 0; i < 10; i++) {
        ualarm(10000, 0);
        CHECK(read(fd[0], &c, 1) == -1 && errno == EINTR);
    }
    close(fd[0]);
    close(fd[1]);
}

/* ── Threads that rely on the order of what others write ── */
static volatile int x, y, r1, r2;
static pthread_barrier_t gate;

static void *fast_side(void *rounds)
{
    for (long i = 0; i < (long)rounds; i++) {
        pthread_barrier_wait(&gate);
        x = 1;
        __asm__ volatile("" ::: "memory"); /* the other side sees to the processor */
        r1 = y;
        pthread_barrier_wait(&gate);
    }
    return NULL;
}

static void barriers(void)
{
    long rounds = 1500, wrong = 0;
    pthread_t t;
    pthread_barrier_init(&gate, NULL, 2);
    CHECK(syscall(SYS_membarrier, 16, 0, 0) == 0); /* register for the next: private, expedited */
    pthread_create(&t, NULL, fast_side, (void *)rounds);
    for (long i = 0; i < rounds; i++) {
        x = y = 0;
        pthread_barrier_wait(&gate);
        y = 1;
        syscall(SYS_membarrier, 8, 0, 0);
        r2 = x;
        pthread_barrier_wait(&gate);
        wrong += !r1 && !r2;
    }
    pthread_join(t, NULL);
    CHECK(wrong == 0);
}

/* ── One file, one lock, for many ── */
static void sharing(void)
{
    enum { PROGRAMS = 4, LINES = 200 };
    int fd = open("/tmp/coretest", O_CREAT | O_TRUNC | O_RDWR | O_APPEND, 0600);
    CHECK(fd >= 0);
    for (int p = 0; p < PROGRAMS; p++) if (!fork()) {
        char line[17];
        for (int i = 0; i < LINES; i++) {
            snprintf(line, sizeof line, "%d %013d\n", p, i);
            if (write(fd, line, 16) != 16) _exit(1);
        }
        _exit(0);
    }
    for (int p = 0, status; p < PROGRAMS; p++) CHECK(wait(&status) > 0 && status == 0);
    char line[17] = "";
    int next[PROGRAMS] = { 0 }, lines = 0;
    lseek(fd, 0, SEEK_SET);
    while (read(fd, line, 16) == 16) {
        int p = line[0] - '0';
        CHECK(p >= 0 && p < PROGRAMS && atoi(line + 2) == next[p]);
        if (p >= 0 && p < PROGRAMS) next[p]++;
        lines++;
    }
    CHECK(lines == PROGRAMS * LINES);
    close(fd);
    unlink("/tmp/coretest");
}

static pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;
static long guarded;
static void *add(void *unused)
{
    for (int i = 0; i < 20000; i++) { pthread_mutex_lock(&mutex); guarded++; pthread_mutex_unlock(&mutex); }
    return unused;
}

static void mutexes(void)
{
    pthread_t t[4];
    for (int i = 0; i < 4; i++) pthread_create(&t[i], NULL, add, NULL);
    for (int i = 0; i < 4; i++) pthread_join(t[i], NULL);
    CHECK(guarded == 4 * 20000);
}

/* ── The clock, and waits that end when they should ── */
static long long ns(struct timespec t) { return t.tv_sec * 1000000000ll + t.tv_nsec; }
static long long asked(clockid_t c) { struct timespec t; CHECK(clock_gettime(c, &t) == 0); return ns(t); }
/* Past the C library, which may read the clock without the kernel. */
static long long kernel(clockid_t c) { struct timespec t; CHECK(syscall(SYS_clock_gettime, c, &t) == 0); return ns(t); }

static void *one_clock(void *unused)
{
    for (int i = 0; i < 5000; i++) {
        long long a = asked(CLOCK_MONOTONIC), b = kernel(CLOCK_MONOTONIC), c = asked(CLOCK_MONOTONIC);
        if (a > b || b > c) { CHECK(!"the clock goes backwards"); return unused; }
    }
    return unused;
}

static void clocks(void)
{
    pthread_t t[4];
    for (int i = 0; i < 4; i++) pthread_create(&t[i], NULL, one_clock, NULL);
    for (int i = 0; i < 4; i++) pthread_join(t[i], NULL);
    for (int i = 0; i < 100; i++) {
        long long a = asked(CLOCK_REALTIME), b = kernel(CLOCK_REALTIME), c = asked(CLOCK_REALTIME);
        CHECK(a <= b && b <= c);
    }
    /* Finer than the ticks of 10 ms: within one of them it goes on. */
    int steps = 0;
    long long first = asked(CLOCK_MONOTONIC), last = first, now;
    while ((now = asked(CLOCK_MONOTONIC)) < first + 50000000) if (now != last) { steps++; last = now; }
    CHECK(steps > 50);
#ifdef __aarch64__
    CHECK(getauxval(AT_SYSINFO_EHDR) != 0);
#endif
}

static void waits(void)
{
    int fd = eventfd(0, 0);
    long long longest = 0;
    for (int i = 0; i < 60; i++) {
        struct timespec for_10 = { 0, 10000000 };
        struct pollfd p = { fd, POLLIN, 0 };
        long long begun = asked(CLOCK_MONOTONIC);
        if (i % 2) CHECK(nanosleep(&for_10, NULL) == 0); else CHECK(poll(&p, 1, 10) == 0);
        long long took = asked(CLOCK_MONOTONIC) - begun;
        CHECK(took >= 10000000);
        longest += took;
    }
    printf("coretest: a wait of 10 ms takes %lld us\n", longest / 60000);
    close(fd);
}

/* ── Whoever waits for something is woken by it, and by it alone ── */
enum { ROUNDS = 400, KINDS = 5 };
static int there[2], back[2];  /* written at [1], read at [0] */
static int by_epoll;

static void await(int fd, short what)
{
    /* Without end: a wake-up that gets lost is a test that stands still. */
    if (by_epoll) {
        int set = epoll_create1(0);
        struct epoll_event e = { .events = what };
        CHECK(set >= 0 && epoll_ctl(set, EPOLL_CTL_ADD, fd, &e) == 0 && epoll_wait(set, &e, 1, -1) == 1);
        close(set);
    } else {
        struct pollfd p = { fd, what, 0 };
        CHECK(poll(&p, 1, -1) == 1);
    }
}

static void *answer(void *unused)
{
    uint64_t v;
    for (int i = 0; i < ROUNDS; i++) { await(there[0], POLLIN); CHECK(read(there[0], &v, 8) == 8); CHECK(write(back[1], &v, 8) == 8); }
    return unused;
}

static void *drain(void *unused)
{
    static char buf[5000];
    long left = 2000000;
    while (left > 0) { await(there[0], POLLIN); long n = read(there[0], buf, sizeof buf); if (n <= 0) break; left -= n; }
    CHECK(left == 0);
    return unused;
}

static void wakes(void)
{
    for (int kind = 0; kind < 2 * KINDS; kind++) {
        pthread_t t;
        by_epoll = kind >= KINDS;
        switch (kind % KINDS) {
        case 0: CHECK(pipe(there) == 0 && pipe(back) == 0); break;
        case 1: there[0] = there[1] = eventfd(0, 0); back[0] = back[1] = eventfd(0, 0); break;
        case 2: CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, there) == 0 && socketpair(AF_UNIX, SOCK_STREAM, 0, back) == 0); break;
        case 3: CHECK(socketpair(AF_UNIX, SOCK_DGRAM, 0, there) == 0 && socketpair(AF_UNIX, SOCK_DGRAM, 0, back) == 0); break;
        case 4: CHECK(socketpair(AF_UNIX, SOCK_SEQPACKET, 0, there) == 0 && pipe(back) == 0); break;
        }
        pthread_create(&t, NULL, answer, NULL);
        for (uint64_t i = 1; i <= ROUNDS; i++) { uint64_t v; CHECK(write(there[1], &i, 8) == 8); await(back[0], POLLIN); CHECK(read(back[0], &v, 8) == 8 && v == i); }
        pthread_join(t, NULL);
        /* Full, and then there is room again. */
        if (kind % KINDS != 1) {
            static char full[4000];
            fcntl(there[1], F_SETFL, O_NONBLOCK);
            pthread_create(&t, NULL, drain, NULL);
            for (long left = 2000000; left > 0;) {
                long n = write(there[1], full, left < 4000 ? left : 4000);
                if (n > 0) left -= n; else { CHECK(errno == EAGAIN); await(there[1], POLLOUT); }
            }
            pthread_join(t, NULL);
        }
        for (int i = 0; i < 2; i++) { close(there[i]); close(back[i]); }
    }
}

int main(int argc, char **argv)
{
    if (argc == 2 && !strcmp(argv[1], "seven")) return 7;
    if (argc == 2 && !strcmp(argv[1], "speed")) return speed();
    cpu_set_t set;
    CHECK(sched_getaffinity(0, sizeof set, &set) == 0 && CPU_COUNT(&set) == sysconf(_SC_NPROCESSORS_ONLN));
    printf("coretest: %d cores\n", CPU_COUNT(&set));
    RUN(protect());
    RUN(snapshots());
    RUN(ends());
    RUN(busy_ones());
    RUN(ping_pong());
    RUN(barriers());
    RUN(sharing());
    RUN(mutexes());
    RUN(clocks());
    RUN(waits());
    RUN(wakes());
    puts(failures ? "coretest: FAILED" : "coretest: ALL OK");
    return failures;
}
