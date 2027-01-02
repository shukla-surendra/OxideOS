/* threadtest.c: POSIX threads on OxideOS, through musl's pthread library.
 *
 * Exits with the number of failed checks. */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <semaphore.h>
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

// From <linux/futex.h>, which Ubuntu's musl-gcc has no copy of.
#define FUTEX_PRIVATE_FLAG        128
#define FUTEX_WAIT_PRIVATE        (0 | FUTEX_PRIVATE_FLAG)
#define FUTEX_WAKE_PRIVATE        (1 | FUTEX_PRIVATE_FLAG)
#define FUTEX_WAIT_BITSET         9
#define FUTEX_WAKE_BITSET_PRIVATE (10 | FUTEX_PRIVATE_FLAG)

static int failed;
#define CHECK(name, cond) do { \
    int ok_ = (cond); \
    failed += !ok_; \
    printf("%s %s\n", ok_ ? "ok  " : "FAIL", name); \
} while (0)

static long now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static struct timespec in_ms(long ms) {
    struct timespec t;
    clock_gettime(CLOCK_REALTIME, &t);
    t.tv_nsec += ms % 1000 * 1000000;
    t.tv_sec += ms / 1000 + t.tv_nsec / 1000000000;
    t.tv_nsec %= 1000000000;
    return t;
}

/* How a child ended: its exit code, or minus the signal that killed it. */
static long wait_code(pid_t pid) {
    int status;
    if (waitpid(pid, &status, 0) != pid) return -1000;
    return WIFEXITED(status) ? WEXITSTATUS(status) : -WTERMSIG(status);
}

/* ── mutex, thread-local storage, floating point ── */
#define N 4
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static long counter;
static __thread long mine = 7;

static void *count(void *arg) {
    long id = (long)arg;
    volatile double x = id;
    for (int i = 0; i < 20000; i++) {
        pthread_mutex_lock(&lock);
        long c = counter;
        if (i % 1000 == 0) sched_yield(); /* let the others try the lock */
        counter = c + 1;
        pthread_mutex_unlock(&lock);
        mine += id;
        x += 0.5;
    }
    int good = mine == 7 + 20000 * id && x == id + 10000.0;
    return (void *)(good ? id * 10 : -1L);
}

/* ── condition variable: a queue with room for one ── */
static pthread_cond_t changed = PTHREAD_COND_INITIALIZER;
static int slot = -1;

static void *produce(void *arg) {
    for (int i = 0; i < 500; i++) {
        pthread_mutex_lock(&lock);
        while (slot != -1) pthread_cond_wait(&changed, &lock);
        slot = i;
        pthread_cond_broadcast(&changed);
        pthread_mutex_unlock(&lock);
    }
    return arg;
}

static void *consume(void *arg) {
    long sum = 0;
    for (int i = 0; i < 250; i++) {
        pthread_mutex_lock(&lock);
        while (slot == -1) pthread_cond_wait(&changed, &lock);
        sum += slot;
        slot = -1;
        pthread_cond_broadcast(&changed);
        pthread_mutex_unlock(&lock);
    }
    (void)arg;
    return (void *)sum;
}

/* ── small helpers ── */
static pthread_barrier_t gate;
static void *meet(void *arg) { return (void *)(long)(pthread_barrier_wait(&gate) == PTHREAD_BARRIER_SERIAL_THREAD) + (long)arg; }
static void *nap(void *arg) { usleep((long)arg * 1000); return NULL; }
static sem_t done;
static void *post(void *arg) { sem_post(&done); return arg; }
static int fds[2];
static void *reader(void *arg) { char c = 0; read(fds[0], &c, 1); (void)arg; return (void *)(long)c; }
static void *ids(void *arg) { ((long *)arg)[0] = getpid(); ((long *)arg)[1] = syscall(SYS_gettid); return NULL; }
static void *spin(void *arg) { for (volatile long i = 0;; i++) ; return arg; }
static void *leave(void *arg) { usleep(20000); exit((int)(long)arg); }
static void *outlive(void *arg) { usleep(50000); return arg; }
static uint32_t word;
static void *fwait(void *arg) {
    long r = syscall(SYS_futex, &word, FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG, 0, NULL, NULL, (long)arg);
    return (void *)(r == 0 ? (long)arg : -1L);
}
/* A lock with an owner: priority inheritance, which PulseAudio's library asks for. */
static pthread_mutex_t owned;
static long owned_count;
static void *count_owned(void *arg) {
    for (int i = 0; i < 200; i++) {
        if (pthread_mutex_lock(&owned)) return (void *)1L;
        long was = owned_count;
        if (i % 100 == 0) usleep(1000); /* so that the others have to wait */
        owned_count = was + 1;
        if (pthread_mutex_unlock(&owned)) return (void *)1L;
    }
    return arg;
}
static uint32_t pair[2];
static void *wait_pair(void *arg) { return (void *)syscall(SYS_futex, &pair[(long)arg], FUTEX_WAIT_PRIVATE, 0, NULL); }
static void *try_owned(void *arg) {
    struct timespec soon;
    (void)arg;
    if (pthread_mutex_trylock(&owned) != EBUSY) return (void *)1L;
    clock_gettime(CLOCK_REALTIME, &soon);
    if ((soon.tv_nsec += 50000000) >= 1000000000) { soon.tv_nsec -= 1000000000; soon.tv_sec++; }
    return (void *)(long)(pthread_mutex_timedlock(&owned, &soon) != ETIMEDOUT);
}
static void *run_false(void *arg) { usleep(20000); execl("/bin/false", "false", NULL); return arg; }
static void *overflow(void *arg) { ((volatile char *)arg)[-1] = 1; return NULL; }
static void *fork_here(void *arg) {
    long me = mine = 42;
    pid_t p = fork();
    if (p == 0) _exit(mine == me && counter == N * 20000 ? 33 : 34);
    (void)arg;
    return (void *)wait_code(p);
}

static void *pass(void *gate)
{
    pthread_mutex_lock(gate);
    pthread_mutex_unlock(gate);
    return NULL;
}

int main(int argc, char **argv) {
    pthread_t t[N], u;
    void *r;
    setvbuf(stdout, NULL, _IOLBF, 0);

    if (argc > 1 && !strcmp(argv[1], "outlive")) {
        pthread_create(&u, NULL, outlive, NULL);
        pthread_exit(NULL);
    }
    if (argc > 1 && !strcmp(argv[1], "spin")) { /* for testing kill by hand */
        pthread_create(&u, NULL, spin, NULL);
        for (;;) pause();
    }

    long good = 1;
    long t0 = now_ms();
    for (long i = 0; i < N; i++) good &= !pthread_create(&t[i], NULL, count, (void *)(i + 1));
    for (long i = 0; i < N; i++) { pthread_join(t[i], &r); good &= r == (void *)((i + 1) * 10); }
    CHECK("threads run, return a value, keep their own TLS and FPU state", good && mine == 7);
    CHECK("mutex protects a counter", counter == N * 20000);
    printf("     (%ld ms)\n", now_ms() - t0);

    t0 = now_ms();
    long sum = 0;
    pthread_create(&t[0], NULL, produce, NULL);
    pthread_create(&t[1], NULL, consume, NULL);
    pthread_create(&t[2], NULL, consume, NULL);
    pthread_join(t[0], NULL);
    for (int i = 1; i < 3; i++) { pthread_join(t[i], &r); sum += (long)r; }
    CHECK("condition variables pass 500 items", sum == 499 * 500 / 2);
    printf("     (%ld ms)\n", now_ms() - t0);

    pthread_barrier_init(&gate, NULL, N);
    for (int i = 0; i < N; i++) pthread_create(&t[i], NULL, meet, NULL);
    sum = 0;
    for (int i = 0; i < N; i++) { pthread_join(t[i], &r); sum += (long)r; }
    CHECK("barrier", sum == 1);

    t0 = now_ms();
    for (int i = 0; i < N; i++) pthread_create(&t[i], NULL, nap, (void *)200L);
    for (int i = 0; i < N; i++) pthread_join(t[i], NULL);
    long took = now_ms() - t0;
    CHECK("four 200 ms sleeps run side by side", took >= 190 && took < 500);

    struct timespec ts = in_ms(100);
    t0 = now_ms();
    pthread_mutex_lock(&lock);
    int e = pthread_cond_timedwait(&changed, &lock, &ts);
    pthread_mutex_unlock(&lock);
    took = now_ms() - t0;
    CHECK("timed wait gives up on time", e == ETIMEDOUT && took >= 80 && took < 300);

    /* Many more threads than there are task slots, over time. */
    sem_init(&done, 0, 0);
    pthread_attr_t at;
    pthread_attr_init(&at);
    pthread_attr_setdetachstate(&at, PTHREAD_CREATE_DETACHED);
    int made = 0;
    for (int i = 0; i < 300; i++) {
        if (pthread_create(&u, &at, post, NULL)) break;
        sem_wait(&done);
        made++;
    }
    CHECK("300 detached threads leave nothing behind", made == 300);

    /* More at once than the system has room for: 1000 tasks. All of them wait
       for the lock, however long making them takes. */
    enum { TOO_MANY = 1100 };
    static pthread_t crowd[TOO_MANY];
    static pthread_mutex_t gate = PTHREAD_MUTEX_INITIALIZER;
    pthread_attr_setdetachstate(&at, PTHREAD_CREATE_JOINABLE);
    pthread_attr_setstacksize(&at, 32768);
    int many = 0;
    pthread_mutex_lock(&gate);
    while (many < TOO_MANY && !(e = pthread_create(&crowd[many], &at, pass, &gate))) many++;
    pthread_mutex_unlock(&gate);
    for (int i = 0; i < many; i++) pthread_join(crowd[i], NULL);
    printf("     (%d threads at once)\n", many);
    CHECK("too many threads is an error, not a crash", many >= 900 && many < TOO_MANY && e == EAGAIN);

    pipe(fds);
    pthread_create(&u, NULL, reader, NULL);
    usleep(30000);
    write(fds[1], "x", 1);
    pthread_join(u, &r);
    CHECK("one thread waits on a pipe another writes to", r == (void *)'x');

    long id[2];
    pthread_create(&u, NULL, ids, id);
    pthread_join(u, NULL);
    CHECK("threads share the pid and have their own tid", id[0] == getpid() && id[1] != id[0]
          && syscall(SYS_gettid) == getpid());

    pthread_create(&t[0], NULL, fwait, (void *)1L);
    pthread_create(&t[1], NULL, fwait, (void *)2L);
    usleep(50000);
    long w = syscall(SYS_futex, &word, FUTEX_WAKE_BITSET_PRIVATE, 9, NULL, NULL, 2);
    pthread_join(t[1], &r);
    long w2 = syscall(SYS_futex, &word, FUTEX_WAKE_PRIVATE, 9, NULL, NULL, 0);
    CHECK("futex bitsets wake the right waiter", w == 1 && r == (void *)2L && w2 == 1);
    pthread_join(t[0], NULL);
    errno = 0;
    w = syscall(SYS_futex, &word, FUTEX_WAIT_PRIVATE, 5, NULL, NULL, 0);
    CHECK("futex does not wait if the value has changed", w == -1 && errno == EAGAIN);
    errno = 0;
    w = syscall(SYS_futex, (void *)0x7000000000, FUTEX_WAKE_PRIVATE, 1, NULL, NULL, 0);
    CHECK("bad futex address is refused", w == -1 && errno == EFAULT);

    pthread_create(&u, NULL, fork_here, NULL);
    pthread_join(u, &r);
    CHECK("a thread can fork", r == (void *)33L);

    pthread_mutexattr_t attr;
    pthread_mutexattr_init(&attr);
    CHECK("a lock can have priority inheritance", pthread_mutexattr_setprotocol(&attr, PTHREAD_PRIO_INHERIT) == 0
          && pthread_mutex_init(&owned, &attr) == 0);
    long bad = 0;
    /* Often: it could hang if one gave it up just when another began to wait. */
    for (int round = 0; round < 10; round++) {
        for (int i = 0; i < N; i++) pthread_create(&t[i], NULL, count_owned, NULL);
        for (int i = 0; i < N; i++) { pthread_join(t[i], &r); bad += (long)r; }
    }
    CHECK("such a lock lets in one at a time", bad == 0 && owned_count == N * 2000);
    pthread_mutex_lock(&owned);
    pthread_create(&u, NULL, try_owned, NULL);
    pthread_join(u, &r);
    CHECK("trying it, and waiting for a time", r == NULL && pthread_mutex_unlock(&owned) == 0);
    word = 0;
    CHECK("only its owner can unlock it", syscall(SYS_futex, &word, 7 | FUTEX_PRIVATE_FLAG, 0, NULL) == -1 && errno == EPERM);

    /* FUTEX_WAKE_OP, as Qt's semaphores use it: add 5 to the second, wake its waiters
       too if it was 0. The second time it is 5 and they sleep on. */
    long op = 1L << 28 | 0L << 24 | 5L << 12 | 0;
    for (long i = 0; i < 2; i++) pthread_create(&t[i], NULL, wait_pair, (void *)i);
    usleep(30000);
    long woken = syscall(SYS_futex, &pair[0], 5 | FUTEX_PRIVATE_FLAG, 1, 9L, &pair[1], op);
    for (int i = 0; i < 2; i++) { pthread_join(t[i], &r); woken += r == NULL ? 10 : 0; }
    CHECK("waking the waiters of two futexes", woken == 22 && pair[1] == 5);
    pthread_create(&u, NULL, wait_pair, (void *)0L);
    usleep(30000);
    woken = syscall(SYS_futex, &pair[0], 5 | FUTEX_PRIVATE_FLAG, 1, 9L, &pair[1], op);
    pthread_join(u, NULL);
    CHECK("the second only if its value was right", woken == 1 && pair[1] == 10);

    /* What ends a process. Each case runs in a child. */
    pid_t p;
    if ((p = fork()) == 0) { pthread_create(&u, NULL, leave, (void *)5L); for (;;) pause(); }
    CHECK("exit in a thread ends the process", wait_code(p) == 5);

    if ((p = fork()) == 0) { pthread_create(&u, NULL, spin, NULL); usleep(30000); _exit(6); }
    CHECK("return from main ends busy threads", wait_code(p) == 6);

    /* In a new program: in a fork, this hung with Ubuntu 22.04's musl (1.2.2).
       After a fork, musl has to tell the kernel again which lock to release
       when the first thread ends; 1.2.5 does. */
    if ((p = fork()) == 0) { execl("/bin/threadtest", "threadtest", "outlive", NULL); _exit(1); }
    t0 = now_ms();
    w = wait_code(p);
    CHECK("the process lives on after main's pthread_exit", w == 0 && now_ms() - t0 >= 30);

    if ((p = fork()) == 0) { pthread_create(&u, NULL, spin, NULL); usleep(20000); kill(getpid(), SIGKILL); _exit(1); }
    CHECK("SIGKILL ends all threads", wait_code(p) == -SIGKILL);

    if ((p = fork()) == 0) {
        pthread_create(&t[0], NULL, spin, NULL);
        pthread_create(&t[1], NULL, run_false, NULL);
        pthread_join(t[1], NULL);
        _exit(9);
    }
    CHECK("a program started by a thread replaces them all", wait_code(p) == 1);

    if ((p = fork()) == 0) {
        size_t size = 64 * 1024;
        char *m = mmap(NULL, size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        mprotect(m + 4096, size - 4096, PROT_READ | PROT_WRITE);
        m[4096] = m[size - 1] = 1; /* these must work */
        pthread_create(&u, NULL, overflow, m + 4096);
        pthread_join(u, NULL);
        _exit(1);
    }
    errno = 0;
    CHECK("touching a guard page ends the process", wait_code(p) == -SIGSEGV);

    printf(failed ? "threadtest: %d FAILED\n" : "threadtest: ALL OK\n", failed);
    return failed;
}
