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
#include <sys/mman.h>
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
    puts(failures ? "coretest: FAILED" : "coretest: ALL OK");
    return failures;
}
