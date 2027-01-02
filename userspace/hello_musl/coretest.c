/* coretest.c: what goes on at the same time on several processor cores must not get into
 * each other's way. On one core all of it must work as well.
 *
 * coretest          the tests; exits with the number of failed checks
 * coretest speed    does work on several cores take as long as on one?
 * coretest parts    only the tests of what needs no more than a part of the kernel
 * coretest waits    how long it takes to wait for 1 ms, in each way there is
 * coretest kernel   how much several programs get done that need the kernel all the time,
 *                   compared with one alone: page faults, reading a file, the network */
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
#include <netinet/in.h>
#include <sys/syscall.h>
#include <sys/sysinfo.h>
#include <sys/time.h>
#include <sys/timerfd.h>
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

/* ── Several programs in the kernel ── */
enum { PAGES = 256, CHUNK = 65536 };
static void faults(void)
{
    char *p = mmap(NULL, PAGES * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) _exit(1);
    for (int i = 0; i < PAGES; i++) p[i * 4096L] = 1;
    munmap(p, PAGES * 4096);
}

static void reads(void)
{
    static char to[CHUNK];
    static int f = -1;
    if (f < 0) {
        char name[32];
        snprintf(name, sizeof name, "/coretest.%d", getpid());
        f = open(name, O_RDWR | O_CREAT | O_TRUNC, 0600);
        unlink(name);
        if (write(f, to, CHUNK) != CHUNK) _exit(1);
    }
    for (int i = 0; i < 16; i++) if (pread(f, to, CHUNK, 0) != CHUNK) _exit(1);
}

static void packets(void)
{
    static int s = -1;
    static struct sockaddr_in a = { .sin_family = AF_INET };
    char text[1000] = "packet";
    if (s < 0) {
        socklen_t n = sizeof a;
        a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        s = socket(AF_INET, SOCK_DGRAM, 0);
        if (bind(s, (void *)&a, n) || getsockname(s, (void *)&a, &n)) _exit(1);
    }
    for (int i = 0; i < 16; i++)
        if (sendto(s, text, sizeof text, 0, (void *)&a, sizeof a) != sizeof text || recv(s, text, sizeof text, 0) != sizeof text) _exit(1);
}

static const struct { const char *name; void (*once)(void); } jobs[] = {
    { "page faults", faults }, { "reads", reads }, { "packets", packets },
};
enum { JOBS = sizeof jobs / sizeof *jobs };

/* Rounds a second of each program; the first one does `first`, the next one the job after it
 * if they are `mixed`. 0 if one could not do it. */
static long rounds_of(int programs, int first, int mixed, long *each)
{
    volatile long *done = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    long all = 0;
    for (int i = 0; i < programs; i++) if (!fork()) {
        void (*once)(void) = jobs[mixed ? (first + i) % JOBS : first].once;
        once();
        long begun = now_ms(), n = 0, t;
        do { once(); n++; } while ((t = now_ms() - begun) < 1000);
        done[i] = n * 1000 / t;
        _exit(0);
    }
    while (wait(NULL) > 0) { }
    for (int i = 0; i < programs; i++) { all = done[i] && (!i || all) ? all + done[i] : 0; if (each) each[i] = done[i]; }
    munmap((void *)done, 4096);
    return all;
}

static int in_kernel(void)
{
    long cores = sysconf(_SC_NPROCESSORS_ONLN), one[JOBS], each[JOBS];
    for (int i = 0; i < JOBS; i++) {
        one[i] = rounds_of(1, i, 0, NULL);
        long all = rounds_of(cores, i, 0, NULL);
        printf("coretest: %s: one program %ld a second, %ld programs %ld: %ld%%\n", jobs[i].name, one[i], cores, all, one[i] ? all * 100 / one[i] : 0);
        if (!one[i] || !all) return 1;
    }
    long share = 0;
    if (!rounds_of(JOBS, 0, 1, each)) return 1;
    for (int i = 0; i < JOBS; i++) share += each[i] * 100 / one[i];
    printf("coretest: one of each at the same time: %ld%%, %ld%% and %ld%% of alone, together %ld%%\n",
           each[0] * 100 / one[0], each[1] * 100 / one[1], each[2] * 100 / one[2], share);
    return 0;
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

/* ── What needs only a part of the kernel, all at once ── */

enum { BLOCKS = 64, BLOCK = 4096, TOUCHED = 512 };
static int shared_file;
static unsigned char byte_at(long at) { return at / BLOCK * 31 + at % 251 + 17; }

static unsigned next(unsigned *seed) { return *seed = *seed * 1103515245 + 12345, *seed >> 8; }

/* Any piece of the file must be as it was written. Returns the wrong ones. */
static void *check_file(void *seed)
{
    unsigned r = (unsigned)(long)seed;
    unsigned char *to = malloc(5 * BLOCK);
    memset(to, 1, 5 * BLOCK);
    long wrong = 0;
    for (long end = now_ms() + 700; now_ms() < end;) {
        long at = next(&r) % (BLOCKS * BLOCK), want = 1 + next(&r) % (5 * BLOCK), rest = BLOCKS * BLOCK - at;
        long got = pread(shared_file, to, want, at);
        if (got != (want < rest ? want : rest)) { wrong++; continue; }
        for (long i = 0; i < got; i++) if (to[i] != byte_at(at + i)) { wrong++; break; }
    }
    free(to);
    return (void *)wrong;
}

/* Other files come and go, in the blocks that others gave up. */
static void other_files(const char *name)
{
    static char other[BLOCKS * BLOCK];
    memset(other, 0xEE, sizeof other);
    for (long end = now_ms() + 700; now_ms() < end;) {
        int f = open(name, O_RDWR | O_CREAT | O_TRUNC, 0600);
        if (write(f, other, sizeof other) != sizeof other) _exit(1);
        if (ftruncate(f, 5000) || fsync(f) || close(f) || unlink(name)) _exit(1);
    }
}

static int ended_well(int programs)
{
    int status, well = 0;
    while (programs-- && wait(&status) > 0) well += status == 0;
    return well;
}

static void files(void)
{
    shared_file = open("/coretest.file", O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(shared_file >= 0);
    unsigned char block[BLOCK];
    for (long b = 0; b < BLOCKS; b++) {
        for (long i = 0; i < BLOCK; i++) block[i] = byte_at(b * BLOCK + i);
        CHECK(write(shared_file, block, BLOCK) == BLOCK);
    }
    for (int i = 0; i < 3; i++) if (!fork()) {
        pthread_t t;
        void *wrong;
        pthread_create(&t, NULL, check_file, (void *)(i * 2L + 1));
        long mine = (long)check_file((void *)(i * 2L + 2));
        pthread_join(t, &wrong);
        _exit(mine || wrong);
    }
    if (!fork()) { other_files("/coretest.other"); _exit(0); }
    CHECK(ended_well(4) == 4);
}

/* Threads that share the place in a file get each byte once. */
static long long read_sum;
static void *read_on(void *unused)
{
    unsigned char to[1000];
    memset(to, 0, sizeof to);
    long long sum = 0;
    for (long n; (n = read(shared_file, to, sizeof to)) > 0;) for (long i = 0; i < n; i++) sum += to[i];
    __atomic_add_fetch(&read_sum, sum, __ATOMIC_SEQ_CST);
    return unused;
}

static void one_place(void)
{
    long long want = 0;
    for (long i = 0; i < BLOCKS * BLOCK; i++) want += byte_at(i);
    for (int round = 0; round < 10; round++) {
        pthread_t t[3];
        read_sum = 0;
        lseek(shared_file, 0, SEEK_SET);
        for (int i = 0; i < 3; i++) pthread_create(&t[i], NULL, read_on, NULL);
        for (int i = 0; i < 3; i++) pthread_join(t[i], NULL);
        CHECK(read_sum == want);
    }
    close(shared_file);
    unlink("/coretest.file");
}

/* Threads touch the same new pages at the same time: each page comes once. */
static int *new_pages;
static pthread_barrier_t touch_now;
static void *touch(void *unused)
{
    for (int round = 0; round < 20; round++) {
        pthread_barrier_wait(&touch_now);
        for (int i = 0; i < TOUCHED; i++) __atomic_add_fetch(new_pages + i * 1024L, 1, __ATOMIC_SEQ_CST);
        pthread_barrier_wait(&touch_now);
        pthread_barrier_wait(&touch_now);
    }
    return unused;
}

static void new_memory(void)
{
    pthread_t t[3];
    pthread_barrier_init(&touch_now, NULL, 4);
    for (int i = 0; i < 3; i++) pthread_create(&t[i], NULL, touch, NULL);
    for (int round = 0; round < 20; round++) {
        int bad = 0;
        new_pages = mmap(NULL, TOUCHED * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        pthread_barrier_wait(&touch_now);
        for (int i = TOUCHED - 1; i >= 0; i--) __atomic_add_fetch(new_pages + i * 1024L, 1, __ATOMIC_SEQ_CST);
        pthread_barrier_wait(&touch_now);
        for (int i = 0; i < TOUCHED; i++) bad += new_pages[i * 1024L] != 4 || new_pages[i * 1024L + 1];
        CHECK(bad == 0);
        munmap(new_pages, TOUCHED * 4096);
        pthread_barrier_wait(&touch_now);
    }
    for (int i = 0; i < 3; i++) pthread_join(t[i], NULL);
}

/* After a fork all write to the same pages at once, and see only their own. */
static void own_copies(void)
{
    int *p = mmap(NULL, TOUCHED * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    for (int round = 1; round <= 15; round++) {
        for (int i = 0; i < TOUCHED; i++) p[i * 1024L] = round, p[i * 1024L + 9] = i;
        for (int who = 1; who <= 3; who++) if (!fork()) {
            int bad = 0;
            for (int i = 0; i < TOUCHED; i++) { bad += p[i * 1024L] != round; p[i * 1024L] = -who; }
            for (int i = 0; i < TOUCHED; i++) bad += p[i * 1024L] != -who || p[i * 1024L + 9] != i;
            _exit(bad != 0);
        }
        for (int i = 0; i < TOUCHED; i++) p[i * 1024L] += 1000;
        int bad = 0;
        for (int i = 0; i < TOUCHED; i++) bad += p[i * 1024L] != round + 1000 || p[i * 1024L + 9] != i;
        CHECK(bad == 0);
        CHECK(ended_well(3) == 3);
    }
    munmap(p, TOUCHED * 4096);
}

/* A thread takes the memory away into which others read. They get all or an error, and
 * nobody else's memory changes. */
static char *volatile target;
static void *read_there(void *file)
{
    long odd = 0;
    while (!stop) { long n = pread((int)(long)file, target, 4 * 4096, 0); odd += n != 4 * 4096 && !(n == -1 && errno == EFAULT); }
    return (void *)odd;
}

static void moving_target(void)
{
    static char data[4 * 4096];
    pthread_t t[2];
    void *odd;
    memset(data, 'x', sizeof data);
    int f = open("/coretest.target", O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(unlink("/coretest.target") == 0 && write(f, data, sizeof data) == sizeof data);
    target = mmap(NULL, 4 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    char *at = target;
    stop = 0;
    for (int i = 0; i < 2; i++) pthread_create(&t[i], NULL, read_there, (void *)(long)f);
    int bad = 0;
    for (long end = now_ms() + 500; now_ms() < end;) {
        memset(at, 0, 4 * 4096);
        munmap(at, 4 * 4096);
        /* Perhaps the same frames, now read-only and of zeros */
        char *new = mmap(at, 4 * 4096, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
        for (int round = 0; round < 5; round++) for (int i = 0; i < 4 * 4096; i += 512) bad += new[i] != 0;
        mprotect(at, 4 * 4096, PROT_READ | PROT_WRITE);
    }
    CHECK(bad == 0);
    stop = 1;
    for (int i = 0; i < 2; i++) { pthread_join(t[i], &odd); CHECK(odd == 0); }
    munmap(at, 4 * 4096);
    close(f);
}

/* While threads close sockets under each other's hands, nobody gets what is for others. */
static volatile int loose = -1;
static int own_socket(struct sockaddr_in *a)
{
    socklen_t n = sizeof *a;
    *a = (struct sockaddr_in){ .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    int s = socket(AF_INET, SOCK_DGRAM, 0);
    if (s >= 0 && (bind(s, (void *)a, n) || getsockname(s, (void *)a, &n))) { close(s); return -1; }
    return s;
}

static void *use_loose(void *stolen)
{
    char got[64];
    memset(got, 0, sizeof got);
    while (!stop) {
        long n = recv(loose, got, sizeof got, MSG_DONTWAIT);
        if (n > 0) ++*(volatile long *)stolen;
    }
    return NULL;
}

static void sockets(void)
{
    for (int who = 0; who < 2; who++) if (!fork()) {
        for (long end = now_ms() + 700, i = 0; now_ms() < end; i++) {
            struct sockaddr_in a;
            int s = own_socket(&a);
            if (s < 0) _exit(2);
            for (int k = 0; k < 5; k++) {
                long text[2] = { who, i * 5 + k }, got[2] = { -1, -1 };
                if (sendto(s, text, sizeof text, 0, (void *)&a, sizeof a) != sizeof text) _exit(3);
                struct pollfd p = { s, POLLIN, 0 };
                if (poll(&p, 1, 2000) != 1 || recv(s, got, sizeof got, 0) != sizeof got || memcmp(text, got, sizeof got)) _exit(4);
            }
            close(s);
        }
        _exit(0);
    }
    pthread_t t[2];
    static volatile long stolen;
    stop = 0;
    for (int i = 0; i < 2; i++) pthread_create(&t[i], NULL, use_loose, (void *)&stolen);
    for (long end = now_ms() + 700; now_ms() < end;) { struct sockaddr_in a; loose = own_socket(&a); sched_yield(); close(loose); }
    stop = 1;
    for (int i = 0; i < 2; i++) pthread_join(t[i], NULL);
    CHECK(stolen == 0);
    CHECK(ended_well(2) == 2);
}

/* Whoever waits for a packet is woken by one that is sent without the kernel's lock. */
static void woken_by_packets(void)
{
    struct sockaddr_in a, b;
    int here = own_socket(&a), there = own_socket(&b), n = 0;
    CHECK(here >= 0 && there >= 0);
    if (!fork()) {
        for (int i = 0; i < 1000; i++) if (recv(there, &n, sizeof n, 0) != sizeof n || sendto(there, &n, sizeof n, 0, (void *)&a, sizeof a) != sizeof n) _exit(1);
        _exit(0);
    }
    long begun = now_ms();
    for (int i = 0; i < 1000; i++) {
        struct pollfd p = { here, POLLIN, 0 };
        int got = -1;
        if (sendto(here, &i, sizeof i, 0, (void *)&b, sizeof b) != sizeof i || poll(&p, 1, 3000) != 1 || recv(here, &got, sizeof got, 0) != sizeof got || got != i) { CHECK(!"an answer"); kill(0, SIGTERM); break; }
    }
    CHECK(now_ms() - begun < 5000); /* and not by the next tick */
    CHECK(ended_well(1) == 1);
    close(here);
    close(there);
}

static long unused_mb(void) { struct sysinfo i; sysinfo(&i); return i.freeram / 1024 * i.mem_unit / 1024; }

static void parts(void)
{
    RUN(files());
    RUN(one_place());
    RUN(moving_target());
    RUN(sockets());
    RUN(woken_by_packets());
    long before = unused_mb();
    RUN(new_memory());
    RUN(own_copies());
    /* They used 160 MB. */
    CHECK(unused_mb() > before - 16);
}

/* ── How exact waits are ── */

static long now_us(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1000000 + t.tv_nsec / 1000; }

enum { WAIT_US = 1000 };
static int alarm_pipe[2];
static void on_alarm(int unused) { char c = (char)unused; if (write(alarm_pipe[1], &c, 1) != 1) _exit(1); }

static void one_nanosleep(void) { nanosleep(&(struct timespec){ 0, WAIT_US * 1000 }, NULL); }
static void one_until(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    t.tv_nsec += WAIT_US * 1000;
    if (t.tv_nsec >= 1000000000) t.tv_nsec -= 1000000000, t.tv_sec++;
    clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &t, NULL);
}
static void one_poll(void) { poll(NULL, 0, WAIT_US / 1000); }
static void one_epoll(void)
{
    static int e = -1;
    struct epoll_event got;
    if (e < 0) e = epoll_create1(0);
    epoll_wait(e, &got, 1, WAIT_US / 1000);
}
static void one_condition(void)
{
    static pthread_mutex_t m = PTHREAD_MUTEX_INITIALIZER;
    static pthread_cond_t c = PTHREAD_COND_INITIALIZER;
    struct timespec t;
    clock_gettime(CLOCK_REALTIME, &t);
    t.tv_nsec += WAIT_US * 1000;
    if (t.tv_nsec >= 1000000000) t.tv_nsec -= 1000000000, t.tv_sec++;
    pthread_mutex_lock(&m);
    pthread_cond_timedwait(&c, &m, &t);
    pthread_mutex_unlock(&m);
}
static void one_timerfd(void)
{
    static int f = -1;
    uint64_t times;
    if (f < 0) f = timerfd_create(CLOCK_MONOTONIC, 0);
    timerfd_settime(f, 0, &(struct itimerspec){ .it_value.tv_nsec = WAIT_US * 1000 }, NULL);
    if (read(f, &times, sizeof times) != sizeof times || times != 1) _exit(1);
}
static void one_alarm(void)
{
    char c;
    setitimer(ITIMER_REAL, &(struct itimerval){ .it_value.tv_usec = WAIT_US }, NULL);
    while (read(alarm_pipe[0], &c, 1) != 1) { }
}
static void one_timer(void)
{
    static timer_t t;
    static int made;
    char c;
    if (!made++) timer_create(CLOCK_MONOTONIC, NULL, &t);
    timer_settime(t, 0, &(struct itimerspec){ .it_value.tv_nsec = WAIT_US * 1000 }, NULL);
    while (read(alarm_pipe[0], &c, 1) != 1) { }
}

static const struct { const char *name; void (*once)(void); } ways[] = {
    { "nanosleep", one_nanosleep }, { "clock_nanosleep", one_until }, { "poll", one_poll }, { "epoll_wait", one_epoll },
    { "pthread_cond_timedwait", one_condition }, { "timerfd", one_timerfd }, { "setitimer", one_alarm }, { "timer_settime", one_timer },
};
enum { WAYS = sizeof ways / sizeof *ways, WAITS = 300 };

static int longer(const void *a, const void *b) { return *(const long *)a > *(const long *)b ? 1 : -1; }

/* Wait for 1 ms in each way, while `busy` other programs compute. None may end early. Returns
 * in how many of the ways more than half of the waits took 2 ms or longer. */
static int all_ways(int busy)
{
    int late = 0;
    pid_t others[64];
    for (int i = 0; i < busy; i++) if (!(others[i] = fork())) { for (;;) work(1000000); }
    if (pipe(alarm_pipe)) return WAYS;
    signal(SIGALRM, on_alarm);
    for (int w = 0; w < WAYS; w++) {
        long took[WAITS], early = 0, slow = 0;
        ways[w].once();
        for (int i = 0; i < WAITS; i++) {
            long begun = now_us();
            ways[w].once();
            took[i] = now_us() - begun;
            early += took[i] < WAIT_US - 1;
            slow += took[i] >= 2 * WAIT_US;
        }
        qsort(took, WAITS, sizeof *took, longer);
        printf("coretest: %d busy, %s: 1 ms took %ld us, the longest %ld, %ld of %d 2 ms or more\n", busy, ways[w].name, took[WAITS / 2], took[WAITS - 1], slow, WAITS);
        CHECK(early == 0);
        late += took[WAITS / 2] >= 2 * WAIT_US;
    }
    signal(SIGALRM, SIG_DFL);
    close(alarm_pipe[0]);
    close(alarm_pipe[1]);
    for (int i = 0; i < busy; i++) { kill(others[i], SIGKILL); waitpid(others[i], NULL, 0); }
    return late;
}

/* A timer that comes again and again keeps the pace: what is late once doesn't add up. */
static long pace(void)
{
    int f = timerfd_create(CLOCK_MONOTONIC, 0);
    uint64_t times, all = 0;
    long begun = now_us();
    timerfd_settime(f, 0, &(struct itimerspec){ { 0, 2000000 }, { 0, 2000000 } }, NULL);
    while (all < 150 && read(f, &times, sizeof times) == sizeof times) all += times;
    close(f);
    return (now_us() - begun) / all;
}

/* The same in short, for every run. The limit is wide: the machine may be a virtual one on a
 * busy host. But it is less than the kernel's tick. */
static void short_waits(void)
{
    if (pipe(alarm_pipe)) return;
    signal(SIGALRM, on_alarm);
    for (int w = 0; w < WAYS; w++) {
        long took[21];
        for (int i = 0; i < 21; i++) {
            long begun = now_us();
            ways[w].once();
            took[i] = now_us() - begun;
            CHECK(took[i] >= WAIT_US - 1);
        }
        qsort(took, 21, sizeof *took, longer);
        if (took[10] >= 7000) printf("coretest: %s: 1 ms took %ld us\n", ways[w].name, took[10]);
        CHECK(took[10] < 7000);
    }
    signal(SIGALRM, SIG_DFL);
    close(alarm_pipe[0]);
    close(alarm_pipe[1]);
    long every = pace();
    CHECK(every >= 1950 && every < 4000);
}

/* Whose time has come goes before programs that compute. Those who compute as well and only
 * sleep for a moment now and then must not keep the others out that way. */
static void fair(void)
{
    enum { MS = 600 };
    int cores = sysconf(_SC_NPROCESSORS_ONLN), all = 3 * cores;
    long *done = mmap(NULL, 65536, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0), sum[2] = { 0, 0 };
    pid_t pid[all];
    for (int i = 0; i < all; i++) if (!(pid[i] = fork())) {
        for (;;) {
            long until = now_us() + 12000;
            while (now_us() < until) { work(2000); done[i * 8]++; }
            if (i >= cores) nanosleep(&(struct timespec){ 0, 1000 }, NULL);
        }
    }
    usleep(MS * 1000);
    for (int i = 0; i < all; i++) { kill(pid[i], SIGKILL); waitpid(pid[i], NULL, 0); sum[i >= cores] += done[i * 8]; }
    long share = sum[0] * 100 / (sum[0] + sum[1] + 1);
    printf("coretest: beside twice as many that sleep for a moment: %ld%%\n", share);
    CHECK(share >= 10);
    munmap(done, 65536);
}

static int exact(void)
{
    int cores = sysconf(_SC_NPROCESSORS_ONLN), late = all_ways(0) + all_ways(cores);
    printf("coretest: every 2 ms: %ld us\n", pace());
    printf("coretest: %d of %d ways too late, together %s\n", late, 2 * WAYS, failures ? "FAILED" : "fine");
    return late + failures;
}

int main(int argc, char **argv)
{
    if (argc == 2 && !strcmp(argv[1], "seven")) return 7;
    if (argc == 2 && !strcmp(argv[1], "speed")) return speed();
    if (argc == 2 && !strcmp(argv[1], "kernel")) return in_kernel();
    if (argc == 2 && !strcmp(argv[1], "parts")) { parts(); puts(failures ? "coretest: FAILED" : "coretest: ALL OK"); return failures; }
    if (argc == 2 && !strcmp(argv[1], "waits")) return exact();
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
    RUN(short_waits());
    RUN(fair());
    RUN(wakes());
    parts();
    puts(failures ? "coretest: FAILED" : "coretest: ALL OK");
    return failures;
}
