/* Tests of signals: handlers, masks, stacks, interrupted calls, crashes. */
#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <pthread.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <ucontext.h>
#include <unistd.h>

static int failures;
#define CHECK(x) do { if (!(x)) { failures++; \
    printf("  line %d: %s (errno %d)\n", __LINE__, #x, errno); } } while (0)
#define RUN(x) do { printf("signaltest: %s\n", #x); x; } while (0)

static volatile sig_atomic_t count, last, nested;
static void *volatile seen_address, *volatile seen_stack;
static sigjmp_buf back;

static void on(int sig, void (*f)(int, siginfo_t *, void *), int flags)
{
    struct sigaction a = { .sa_sigaction = f, .sa_flags = SA_SIGINFO | flags };
    CHECK(sigaction(sig, &a, NULL) == 0);
}

static void counter(int sig, siginfo_t *info, void *context)
{
    volatile double clobber = 1.0;
    for (int i = 0; i < 20; i++) clobber = clobber * 1.5 + i; /* other values in the FPU registers */
    count++;
    last = info->si_signo == sig ? sig : -1;
    seen_stack = __builtin_frame_address(0);
}

static void handlers(void)
{
    struct sigaction old;
    double x = 0.1, sum = 0;
    on(SIGUSR1, counter, 0);
    count = 0;
    for (int i = 1; i <= 100; i++) {
        sum += x * i;
        raise(SIGUSR1);
        if (count != i) break; /* raise returns after the handler ran */
    }
    CHECK(count == 100 && last == SIGUSR1 && sum > 504.99 && sum < 505.01);
    CHECK(kill(getpid(), SIGUSR1) == 0 && count == 101);
    CHECK(sigaction(SIGUSR1, NULL, &old) == 0 && old.sa_sigaction == counter && old.sa_flags & SA_SIGINFO);
    errno = 0;
    CHECK(sigaction(SIGKILL, &old, NULL) == -1 && errno == EINVAL);
    signal(SIGUSR1, SIG_IGN);
    CHECK(raise(SIGUSR1) == 0 && count == 101);
    on(SIGUSR1, counter, SA_RESETHAND);
    raise(SIGUSR1);
    CHECK(count == 102 && sigaction(SIGUSR1, NULL, &old) == 0 && old.sa_handler == SIG_DFL);
    /* one of the numbers above 31 */
    on(SIGRTMIN + 3, counter, 0);
    CHECK(raise(SIGRTMIN + 3) == 0 && count == 103 && last == SIGRTMIN + 3);
}

static void nest(int sig, siginfo_t *info, void *context)
{
    if (++nested > 3) return;
    int before = nested;
    raise(sig);
    if (nested != before) last = 1; /* it ran inside of this one */
}

static void masks(void)
{
    sigset_t set, old, pending;
    on(SIGUSR1, counter, 0);
    on(SIGUSR2, counter, 0);
    count = 0;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    CHECK(sigprocmask(SIG_BLOCK, &set, &old) == 0 && !sigismember(&old, SIGUSR1));
    raise(SIGUSR1);
    raise(SIGUSR1);
    CHECK(count == 0 && sigpending(&pending) == 0 && sigismember(&pending, SIGUSR1) && !sigismember(&pending, SIGUSR2));
    raise(SIGUSR2);
    CHECK(count == 1 && last == SIGUSR2);
    CHECK(sigprocmask(SIG_SETMASK, &old, &set) == 0 && sigismember(&set, SIGUSR1) && count == 2 && last == SIGUSR1);
    /* blocked in its own handler, unless SA_NODEFER */
    nested = 0;
    on(SIGUSR1, nest, 0);
    last = 0;
    raise(SIGUSR1);
    CHECK(nested == 4 && last == 0);
    nested = 0;
    on(SIGUSR1, nest, SA_NODEFER);
    raise(SIGUSR1);
    CHECK(nested == 4 && last == 1);
    CHECK(sigprocmask(SIG_SETMASK, NULL, &set) == 0 && !sigismember(&set, SIGUSR1));
}

/* sigwait, sigtimedwait: a blocked signal is taken, and its handler does not run */
static void waited_for(void)
{
    sigset_t set, old, pending;
    siginfo_t info;
    struct timespec soon = { .tv_nsec = 40000000 }, none = { 0 }, long_time = { .tv_sec = 5 };
    int sig = 0, status;
    on(SIGUSR1, counter, 0);
    on(SIGUSR2, counter, 0);
    count = 0;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    sigprocmask(SIG_BLOCK, &set, &old);
    raise(SIGUSR1);
    CHECK(sigwait(&set, &sig) == 0 && sig == SIGUSR1 && count == 0);
    CHECK(sigpending(&pending) == 0 && !sigismember(&pending, SIGUSR1));
    errno = 0;
    CHECK(sigtimedwait(&set, &info, &none) == -1 && errno == EAGAIN);
    CHECK(sigtimedwait(&set, &info, &soon) == -1 && errno == EAGAIN);
    /* one that comes while it waits */
    pid_t me = getpid(), p = fork();
    if (!p) { usleep(30000); kill(me, SIGUSR1); _exit(0); }
    CHECK(sigtimedwait(&set, &info, &long_time) == SIGUSR1 && info.si_signo == SIGUSR1 && count == 0);
    waitpid(p, &status, 0);
    /* another, with a handler, ends the wait */
    if (!(p = fork())) { usleep(30000); kill(me, SIGUSR2); _exit(0); }
    errno = 0;
    CHECK(syscall(SYS_rt_sigtimedwait, &set, NULL, &long_time, 8) == -1 && errno == EINTR && count == 1 && last == SIGUSR2);
    waitpid(p, &status, 0);
    sigprocmask(SIG_SETMASK, &old, NULL);
}

static void on_other_stack(void)
{
    static char stack[32768];
    stack_t s = { .ss_sp = stack, .ss_size = sizeof stack }, old;
    CHECK(sigaltstack(&s, &old) == 0 && old.ss_flags & SS_DISABLE);
    on(SIGUSR1, counter, SA_ONSTACK);
    raise(SIGUSR1);
    CHECK((char *)seen_stack > stack && (char *)seen_stack < stack + sizeof stack);
    on(SIGUSR1, counter, 0);
    raise(SIGUSR1);
    CHECK((char *)seen_stack < stack || (char *)seen_stack > stack + sizeof stack);
    s.ss_flags = SS_DISABLE;
    CHECK(sigaltstack(&s, &old) == 0 && old.ss_sp == stack);
}

static void crash(int sig, siginfo_t *info, void *context)
{
    seen_address = info->si_addr;
    last = sig;
    siglongjmp(back, 1);
}

static void make_writable(int sig, siginfo_t *info, void *context)
{
    count++;
    mprotect((void *)((uintptr_t)info->si_addr & ~4095UL), 4096, PROT_READ | PROT_WRITE);
}

static void skip_instruction(int sig, siginfo_t *info, void *context)
{
#ifdef __aarch64__
    ((ucontext_t *)context)->uc_mcontext.pc += 4;
#else
    ((ucontext_t *)context)->uc_mcontext.gregs[REG_RIP] += 2; /* ud2 */
#endif
    count++;
}

static void crashes(void)
{
    sigset_t set;
    on(SIGSEGV, crash, 0);
    if (!sigsetjmp(back, 1)) *(volatile int *)0x1234 = 1;
    CHECK(last == SIGSEGV && seen_address == (void *)0x1234);
    CHECK(sigprocmask(SIG_SETMASK, NULL, &set) == 0 && !sigismember(&set, SIGSEGV));
    /* memory made usable when it is first used, as garbage collectors do */
    volatile char *p = mmap(NULL, 4096, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    count = 0;
    on(SIGSEGV, make_writable, 0);
    p[7] = 42;
    CHECK(count == 1 && p[7] == 42);
    on(SIGILL, skip_instruction, 0);
#ifdef __aarch64__
    __asm__ volatile("udf #0");
    CHECK(count == 2);
#else
    __asm__ volatile("ud2");
    CHECK(count == 2);
    on(SIGFPE, crash, 0);
    if (!sigsetjmp(back, 1)) __asm__ volatile("xor %%ecx, %%ecx; mov $1, %%eax; cltd; idivl %%ecx" ::: "eax", "ecx", "edx");
    CHECK(last == SIGFPE); /* ARM divides by 0 without complaint */
#endif
    signal(SIGSEGV, SIG_DFL);
    int status;
    if (fork() == 0) { *(volatile int *)0x1234 = 1; _exit(0); }
    CHECK(wait(&status) > 0 && WIFSIGNALED(status) && WTERMSIG(status) == SIGSEGV);
}

static void timer(long first_us, long every_us)
{
    struct itimerval t = { { 0, every_us }, { 0, first_us } };
    CHECK(setitimer(ITIMER_REAL, &t, NULL) == 0);
}

static void *expected;
static volatile int good;
static void by_timer(int n, siginfo_t *i, void *c) { (void)c; good += n == SIGUSR1 && i->si_code == SI_TIMER && i->si_value.sival_ptr == expected; }
static void in_thread(union sigval v) { if (v.sival_int == 42) __atomic_add_fetch(&good, 1, __ATOMIC_SEQ_CST); }

/* timer_create: with a signal, and with a thread */
static void timers(void)
{
    timer_t t;
    struct sigaction a = { .sa_sigaction = by_timer, .sa_flags = SA_SIGINFO | SA_RESTART };
    sigaction(SIGUSR1, &a, NULL);
    expected = &failures;
    struct sigevent e = { .sigev_notify = SIGEV_SIGNAL, .sigev_signo = SIGUSR1, .sigev_value.sival_ptr = expected };
    struct itimerspec once = { { 0, 0 }, { 0, 30000000 } }, often = { { 0, 20000000 }, { 0, 20000000 } }, left;
    good = 0;
    CHECK(timer_create(CLOCK_MONOTONIC, &e, &t) == 0);
    CHECK(timer_settime(t, 0, &once, NULL) == 0 && timer_gettime(t, &left) == 0 && left.it_value.tv_nsec > 0);
    usleep(200000); usleep(100000);
    CHECK(good == 1 && timer_gettime(t, &left) == 0 && left.it_value.tv_nsec == 0);
    clock_gettime(CLOCK_REALTIME, &once.it_value);
    CHECK(timer_delete(t) == 0 && timer_create(CLOCK_REALTIME, &e, &t) == 0);
    once.it_value.tv_sec++;
    CHECK(timer_settime(t, TIMER_ABSTIME, &once, NULL) == 0 && timer_gettime(t, &left) == 0 && left.it_value.tv_sec <= 1);
    CHECK(pause() == -1 && good == 2 && timer_delete(t) == 0);
    struct sigevent th = { .sigev_notify = SIGEV_THREAD, .sigev_notify_function = in_thread, .sigev_value.sival_int = 42 };
    good = 0;
    CHECK(timer_create(CLOCK_MONOTONIC, &th, &t) == 0 && timer_settime(t, 0, &often, NULL) == 0);
    usleep(300000);
    CHECK(good > 3 && timer_delete(t) == 0);
    signal(SIGUSR1, SIG_DFL);
}

static void interrupted(void)
{
    int p[2], status;
    char c = 0;
    struct timespec from, to, second = { 1, 0 };
    pipe(p);
    count = 0;
    on(SIGALRM, counter, 0);
    timer(50000, 0);
    errno = 0;
    CHECK(read(p[0], &c, 1) == -1 && errno == EINTR && count == 1);
    timer(50000, 0);
    clock_gettime(CLOCK_MONOTONIC, &from);
    CHECK(nanosleep(&second, NULL) == -1 && errno == EINTR && count == 2);
    clock_gettime(CLOCK_MONOTONIC, &to);
    CHECK((to.tv_sec - from.tv_sec) * 1000 + (to.tv_nsec - from.tv_nsec) / 1000000 < 700);
    timer(50000, 0);
    CHECK(pause() == -1 && errno == EINTR && count == 3);
    /* and made again: the child writes only after several signals */
    on(SIGALRM, counter, SA_RESTART);
    timer(20000, 20000);
    pid_t child = fork();
    if (child == 0) { usleep(200000); usleep(100000); write(p[1], "x", 1); usleep(100000); _exit(7); }
    CHECK(read(p[0], &c, 1) == 1 && c == 'x' && count > 6);
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 7);
    timer(0, 0);
    int now = count;
    usleep(60000);
    CHECK(count == now);
    /* a signal that does nothing interrupts nothing */
    signal(SIGCHLD, SIG_DFL);
    if (fork() == 0) _exit(0);
    second.tv_sec = 0;
    second.tv_nsec = 200000000;
    CHECK(nanosleep(&second, NULL) == 0);
    wait(NULL);
    close(p[0]);
    close(p[1]);
}

/* The way shells wait for their children. */
static void children(void)
{
    sigset_t block, old;
    on(SIGCHLD, counter, SA_RESTART);
    sigemptyset(&block);
    sigaddset(&block, SIGCHLD);
    for (int i = 0; i < 20; i++) {
        int status;
        count = 0;
        sigprocmask(SIG_BLOCK, &block, &old);
        pid_t child = fork();
        if (child == 0) { if (i % 2) usleep(20000); _exit(i); }
        while (!count) sigsuspend(&old);
        CHECK(waitpid(child, &status, WNOHANG) == child && WEXITSTATUS(status) == i);
        sigprocmask(SIG_SETMASK, &old, NULL);
    }
    signal(SIGCHLD, SIG_DFL);
}

static void through_exec(const char *self)
{
    int status;
    on(SIGUSR1, counter, 0);
    signal(SIGUSR2, SIG_IGN);
    if (fork() == 0) { execl(self, self, "child", NULL); _exit(99); }
    CHECK(wait(&status) > 0 && WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static int child(void)
{
    struct sigaction a, b;
    sigaction(SIGUSR1, NULL, &a);
    sigaction(SIGUSR2, NULL, &b);
    /* The program that runs, by the name that every program can use for itself, is what
       its path leads to. Those built into the kernel have no file: neither is found. */
    struct stat st, named;
    char path[256] = "";
    CHECK(readlink("/proc/self/exe", path, sizeof path - 1) > 0);
    int found = stat("/proc/self/exe", &st);
    CHECK(found == stat(path, &named) && (found < 0 || (st.st_ino == named.st_ino && st.st_size == named.st_size)));
    return failures || !(a.sa_handler == SIG_DFL && b.sa_handler == SIG_IGN);
}

static volatile int stop;
static void *spin(void *arg)
{
    volatile double x = 1;
    while (!stop) x = x * 1.0000001;
    return NULL;
}

static void *sleeper(void *arg) { for (;;) sleep(10); return arg; }

static void threads(void)
{
    pthread_t t, s;
    void *result;
    on(SIGUSR1, counter, 0);
    pthread_create(&t, NULL, spin, NULL);
    count = 0;
    for (int i = 0; i < 20; i++) { CHECK(pthread_kill(t, SIGUSR1) == 0); usleep(20000); }
    stop = 1;
    pthread_join(t, NULL);
    CHECK(count == 20);
    pthread_create(&s, NULL, sleeper, NULL);
    usleep(20000);
    CHECK(pthread_cancel(s) == 0 && pthread_join(s, &result) == 0 && result == PTHREAD_CANCELED);
}

/* A handler uses all registers, the program must not notice: also those for
 * floating point, and what it finds in the context is what was there. */
static void registers_kept(void)
{
#ifdef __aarch64__
    unsigned long flags;
    double kept;
    count = 0;
    on(SIGILL, skip_instruction, 0);
    __asm__ volatile("fmov d9, #1.5\n cmp xzr, xzr\n udf #0\n mrs %0, nzcv\n fmov %d1, d9"
                     : "=r"(flags), "=w"(kept) : : "d9", "cc", "memory");
    CHECK(count == 1 && flags == 0x60000000 && kept == 1.5);
#endif
}

/* memmove copies backwards with the direction flag set. An interrupt or a call
 * must not take the flag into the kernel, nor lose it. */
static void direction(void)
{
#ifndef __aarch64__
    unsigned long flags;
    struct timespec start, now;
    clock_gettime(CLOCK_MONOTONIC, &start);
    do {
        long pid = 39; /* getpid */
        __asm__ volatile("std\n mov $20000000, %%ecx\n 1: dec %%ecx\n jnz 1b\n syscall\n pushfq\n pop %1\n cld"
                         : "+a"(pid), "=r"(flags) : : "rcx", "r11", "cc", "memory");
        CHECK(pid == getpid() && (flags & 0x400));
        clock_gettime(CLOCK_MONOTONIC, &now);
    } while (!failures && now.tv_sec - start.tv_sec < 2);
#endif
}

/* Several processes that all start others and wait for them: none may lose one. */
static void many_children(void)
{
    pid_t by[60]; /* more than ran before: it went wrong when the table of processes grew */
    int status;
    signal(SIGCHLD, SIG_DFL);
    for (int i = 0; i < 60; i++) if (!(by[i] = fork())) {
        int bad = 0;
        for (int round = 0; round < 8; round++) {
            pid_t a = fork();
            if (!a) _exit(3);
            pid_t b = fork();
            if (!b) _exit(4);
            usleep(1000 * ((round + i) % 4)); /* they have ended, and wait to be asked */
            bad += waitpid(b, &status, 0) != b || WEXITSTATUS(status) != 4;
            bad += waitpid(a, &status, 0) != a || WEXITSTATUS(status) != 3;
        }
        _exit(bad);
    }
    for (int i = 0; i < 60; i++) CHECK(waitpid(by[i], &status, 0) == by[i] && status == 0);
}

/* Signals to read, with poll and epoll: how Postgres waits. */
static void read_signals(void)
{
    struct signalfd_siginfo info[2];
    struct epoll_event event = { .events = EPOLLIN | EPOLLET };
    sigset_t set, old, left;
    pid_t child;
    int status;
    sigemptyset(&set);
    sigaddset(&set, SIGURG);
    sigprocmask(SIG_BLOCK, &set, &old);
    int fd = signalfd(-1, &set, SFD_NONBLOCK | SFD_CLOEXEC), all = epoll_create1(0);
    struct pollfd p = { .fd = fd, .events = POLLIN };
    CHECK(fd >= 0 && epoll_ctl(all, EPOLL_CTL_ADD, fd, &event) == 0);
    CHECK(poll(&p, 1, 0) == 0 && read(fd, info, sizeof info) == -1 && errno == EAGAIN);
    for (int i = 0; i < 2; i++) { /* sent by another, while we wait */
        if ((child = fork()) == 0) { usleep(50000); kill(getppid(), SIGURG); _exit(0); }
        CHECK(epoll_wait(all, &event, 1, 3000) == 1 && poll(&p, 1, 0) == 1);
        CHECK(read(fd, info, sizeof info) == sizeof info[0] && info[0].ssi_signo == SIGURG);
        CHECK(poll(&p, 1, 0) == 0 && sigpending(&left) == 0 && !sigismember(&left, SIGURG));
        waitpid(child, &status, 0);
    }
    /* other signals; and one that waits in read */
    sigaddset(&set, SIGUSR2);
    sigprocmask(SIG_BLOCK, &set, NULL);
    CHECK(signalfd(fd, &set, 0) == fd && raise(SIGUSR2) == 0 && read(fd, info, sizeof info) == sizeof info[0] && info[0].ssi_signo == SIGUSR2);
    int slow = signalfd(-1, &set, 0);
    if ((child = fork()) == 0) { usleep(50000); kill(getppid(), SIGUSR2); _exit(0); }
    CHECK(read(slow, info, sizeof info[0]) == sizeof info[0] && info[0].ssi_signo == SIGUSR2);
    waitpid(child, &status, 0);
    CHECK(read(fd, info, 100) == -1 && errno == EINVAL);
    CHECK(signalfd(all, &set, 0) == -1 && errno == EINVAL);
    close(slow);
    close(fd);
    close(all);
    sigprocmask(SIG_SETMASK, &old, NULL);
}

/* Several pieces at a place of a file. */
static void pieces(void)
{
    char a[4] = "", b[4] = "", name[] = "/tmp/signaltest.XXXXXX";
    struct iovec out[2] = { { "abc", 3 }, { "defg", 4 } }, in[2] = { { a, 3 }, { b, 3 } };
    int f = mkstemp(name);
    unlink(name);
    CHECK(write(f, "0123456789", 10) == 10 && pwritev(f, out, 2, 2) == 7 && lseek(f, 0, SEEK_CUR) == 10);
    CHECK(preadv(f, in, 2, 1) == 6 && !strcmp(a, "1ab") && !strcmp(b, "cde") && lseek(f, 0, SEEK_CUR) == 10);
    CHECK(preadv(f, in, 2, 8) == 2 && preadv(f, in, 2, -1) == -1 && errno == EINVAL);
    close(f);
}

/* The letter for a process's state in /proc. */
static char state_of(pid_t pid)
{
    char path[40], text[300] = "";
    snprintf(path, sizeof path, "/proc/%d/stat", pid);
    FILE *f = fopen(path, "r");
    if (!f) return 0;
    (void)!fread(text, 1, sizeof text - 1, f);
    fclose(f);
    char *end = strrchr(text, ')');
    return end ? end[2] : 0;
}

static void *count_up(void *at) { for (;;) ++*(volatile long *)at; return NULL; }

/* Stopped programs stand still, and go on where they were. */
static void stopping(void)
{
    volatile long *n = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    int status = 0;
    siginfo_t info;
    for (int threads = 1; threads <= 3; threads += 2) {
        pid_t child = fork();
        if (!child) {
            pthread_t t;
            setpgid(0, 0);
            for (int i = 1; i < threads; i++) pthread_create(&t, NULL, count_up, (void *)&n[i]);
            count_up((void *)&n[0]);
        }
        usleep(200000);
        CHECK(waitpid(child, &status, WNOHANG | WUNTRACED | WCONTINUED) == 0);
        CHECK(kill(child, threads == 1 ? SIGSTOP : SIGTSTP) == 0 && waitpid(child, &status, WUNTRACED) == child);
        CHECK(WIFSTOPPED(status) && WSTOPSIG(status) == (threads == 1 ? SIGSTOP : SIGTSTP) && state_of(child) == 'T');
        usleep(50000); /* until the other cores have heard of it */
        long before[3] = { n[0], n[1], n[2] };
        usleep(200000);
        CHECK(before[0] > 0 && before[0] == n[0] && before[1] == n[1] && before[2] == n[2]);
        CHECK(waitpid(child, &status, WNOHANG | WUNTRACED) == 0); /* told once */
        CHECK(kill(child, SIGTERM) == 0);
        usleep(50000);
        CHECK(waitpid(child, &status, WNOHANG) == 0);             /* comes when it goes on */
        CHECK(kill(child, SIGCONT) == 0 && waitpid(child, &status, 0) == child && WIFSIGNALED(status) && WTERMSIG(status) == SIGTERM);
    }
    pid_t child = fork();
    if (!child) { setpgid(0, 0); struct timespec t = { 0, 300000000 }; _exit(nanosleep(&t, NULL) ? 1 : 7); }
    usleep(50000);
    CHECK(kill(child, SIGSTOP) == 0 && waitid(P_PID, child, &info, WSTOPPED) == 0 && info.si_code == CLD_STOPPED && info.si_status == SIGSTOP);
    usleep(500000);
    CHECK(state_of(child) == 'T' && kill(child, SIGCONT) == 0);
    CHECK(waitpid(child, &status, WCONTINUED) == child && (WIFCONTINUED(status) || WIFEXITED(status)));
    if (WIFCONTINUED(status)) CHECK(waitpid(child, &status, 0) == child);
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 7); /* its sleep was not cut short */

    if (!(child = fork())) { raise(SIGSTOP); _exit(5); }
    CHECK(waitpid(child, &status, WUNTRACED) == child && WIFSTOPPED(status) && kill(child, SIGCONT) == 0);
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 5);
    /* blocked: when it is let through */
    if (!(child = fork())) {
        sigset_t set;
        setpgid(0, 0); sigemptyset(&set); sigaddset(&set, SIGTSTP);
        sigprocmask(SIG_BLOCK, &set, NULL); raise(SIGTSTP); n[0] = -1;
        sigprocmask(SIG_UNBLOCK, &set, NULL); _exit(6);
    }
    CHECK(waitpid(child, &status, WUNTRACED) == child && WIFSTOPPED(status) && n[0] == -1);
    CHECK(kill(child, SIGKILL) == 0 && waitpid(child, &status, 0) == child && WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL);
    /* its handler goes before, and nobody else could let this one go on */
    if (!(child = fork())) { count = 0; on(SIGTSTP, counter, 0); raise(SIGTSTP); _exit(count); }
    CHECK(waitpid(child, &status, WUNTRACED) == child && WIFEXITED(status) && WEXITSTATUS(status) == 1);
    if (!(child = fork())) { setsid(); raise(SIGTSTP); _exit(8); }
    CHECK(waitpid(child, &status, WUNTRACED) == child && WIFEXITED(status) && WEXITSTATUS(status) == 8);
    munmap((void *)n, 4096);
}

/* Writing where nobody reads any more. */
static void broken_pipe(void)
{
    int status;
    for (int kind = 0; kind < 4; kind++) {
        pid_t child = fork();
        if (!child) {
            int p[2];
            if (kind & 1) { CHECK(!socketpair(AF_UNIX, SOCK_STREAM, 0, p)); int t = p[0]; p[0] = p[1]; p[1] = t; } else CHECK(!pipe(p));
            close(p[0]);
            if (kind & 1) _exit(kind & 2 ? send(p[1], "x", 1, MSG_NOSIGNAL) == -1 && errno == EPIPE ? 9 : 1 : write(p[1], "x", 1));
            if (kind & 2) signal(SIGPIPE, SIG_IGN);
            _exit(write(p[1], "x", 1) == -1 && errno == EPIPE ? 9 : 1);
        }
        CHECK(waitpid(child, &status, 0) == child);
        if (kind & 2) CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 9);
        else CHECK(WIFSIGNALED(status) && WTERMSIG(status) == SIGPIPE);
    }
}

int main(int argc, char **argv)
{
    if (argc > 1) return child();
    RUN(handlers());
    RUN(masks());
    RUN(waited_for());
    RUN(read_signals());
    RUN(pieces());
    RUN(on_other_stack());
    RUN(crashes());
    RUN(interrupted());
    RUN(timers());
    RUN(children());
    RUN(stopping());
    RUN(broken_pipe());
    RUN(through_exec("/bin/signaltest"));
    RUN(threads());
    RUN(registers_kept());
    RUN(direction());
    RUN(many_children());
    puts(failures ? "signaltest: FAILED" : "signaltest: ALL OK");
    return failures != 0;
}
