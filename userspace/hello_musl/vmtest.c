/* Tests of what very large programs need: reserved, lazy, shared and moved
 * memory, files in memory, hundreds of threads, and assorted calls. */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

// musl has statx() from 1.2.5 on; Ubuntu's is older.
struct kernel_statx {
    uint32_t stx_mask, stx_blksize;
    uint64_t stx_attributes;
    uint32_t stx_nlink, stx_uid, stx_gid;
    uint16_t stx_mode, pad;
    uint64_t stx_ino, stx_size, stx_blocks, stx_attributes_mask;
    struct { int64_t tv_sec; uint32_t tv_nsec; int32_t pad; } stx_atime, stx_btime, stx_ctime, stx_mtime;
    uint32_t stx_rdev_major, stx_rdev_minor, stx_dev_major, stx_dev_minor;
    uint64_t rest[14];
};
_Static_assert(sizeof(struct kernel_statx) == 256, "as in the kernel");
#ifdef __aarch64__
#define SYS_STATX 291
#else
#define SYS_STATX 332
#endif
static int kernel_statx(int dir, const char *path, int flags, unsigned mask, struct kernel_statx *to) {
    return syscall(SYS_STATX, dir, path, flags, mask, to);
}

static volatile int failures; /* also counted right before an expected fault */
#define CHECK(x) do { if (!(x)) { failures++; \
    printf("  line %d: %s (errno %d)\n", __LINE__, #x, errno); } } while (0)
#define RUN(x) do { printf("vmtest: %s\n", #x); x; } while (0)

#define PAGE 4096UL
#define RW (PROT_READ | PROT_WRITE)
#define ANON (MAP_PRIVATE | MAP_ANONYMOUS)

static sigjmp_buf back;
static void fault(int sig) { siglongjmp(back, sig); }
#define FAULTS(x) (sigsetjmp(back, 1) ? 1 : ((void)(x), 0))

static void reservations(void)
{
    /* Far more than there is memory */
    char *p = mmap(NULL, 64UL << 30, PROT_NONE, ANON | MAP_NORESERVE, -1, 0);
    CHECK(p != MAP_FAILED);
    if (p == MAP_FAILED) return;
    CHECK(FAULTS(*(volatile char *)p));
    char *mid = p + (40UL << 30);
    CHECK(mprotect(mid, 1 << 20, RW) == 0);
    mid[5] = 1;
    CHECK(mid[5] == 1 && mid[PAGE] == 0);
    CHECK(FAULTS(*(volatile char *)(mid - 1)) && FAULTS(*(volatile char *)(mid + (1 << 20))));
    /* Closed again, it is closed to system calls, too, and keeps what it has. */
    CHECK(mprotect(mid, PAGE, PROT_NONE) == 0);
    CHECK(pipe((int *)mid) == -1 && errno == EFAULT);
    CHECK(mprotect(mid, PAGE, RW) == 0 && mid[5] == 1);
    CHECK(mmap(mid, PAGE, RW, ANON | MAP_FIXED, -1, 0) == mid && mid[5] == 0);
    CHECK(munmap(p, 64UL << 30) == 0 && FAULTS(*(volatile char *)mid));

    char *lazy = mmap(NULL, 16UL << 30, RW, ANON | MAP_NORESERVE, -1, 0);
    CHECK(lazy != MAP_FAILED);
    for (unsigned long i = 0; i < 16; i++) lazy[i << 30] = i;
    for (unsigned long i = 0; i < 16; i++) CHECK(lazy[i << 30] == (char)i && lazy[(i << 30) + PAGE] == 0);
    munmap(lazy, 16UL << 30);
}

/* What is set to read-only stays as it is, whoever tries: this program, a system call
 * on its behalf, or the other side of a fork. Chromium makes sure of that as it starts. */
static const char constant[2 * PAGE] = "constant";
static char data[3 * PAGE] __attribute__((aligned(4096))) = "data";
static int keeps(char *p)
{
    int pipe_[2], ok;
    char was = *p;
    if (!FAULTS(*(volatile char *)p = 'x')) return 0;
    if (pipe(pipe_) || write(pipe_[1], "xy", 2) != 2) return 0;
    ok = read(pipe_[0], p, 1) == -1 && errno == EFAULT
      && syscall(SYS_prlimit64, 0, RLIMIT_NPROC, 0, p) == -1 && errno == EFAULT
      && syscall(SYS_fstat, pipe_[0], p) == -1 && errno == EFAULT
      && syscall(SYS_getcwd, p, 64) == -1 && errno == EFAULT
      && write(pipe_[1], p, 1) == 1 && *(volatile char *)p == was;
    close(pipe_[0]); close(pipe_[1]);
    return ok;
}
static void read_only_memory(void)
{
    char *p = mmap(NULL, 4 * PAGE, RW, ANON, -1, 0);
    strcpy(p, "one"); strcpy(p + PAGE, "two");
    CHECK(mprotect(p, PAGE, PROT_READ) == 0 && mprotect(p + 2 * PAGE, PAGE, PROT_READ) == 0);
    CHECK(keeps(p) && keeps(p + 2 * PAGE) && !strcmp(p, "one")); /* used before, and not */
    p[PAGE] = 'T'; p[3 * PAGE] = 'x';

    /* A fork keeps the rights. When one side may write again, the other sees nothing of it. */
    int status;
    pid_t child = fork();
    if (child == 0) {
        int ok = keeps(p) && mprotect(p, PAGE, RW) == 0 && strcpy(p, "child") && !strcmp(p, "child");
        _exit(ok ? 0 : 1);
    }
    CHECK(waitpid(child, &status, 0) == child && status == 0);
    CHECK(keeps(p) && !strcmp(p, "one"));
    CHECK(mprotect(p, PAGE, RW) == 0 && strcpy(p, "again") && !strcmp(p, "again"));
    child = fork(); /* now it is copy-on-write, and then closed */
    if (child == 0) { sleep(1); _exit(strcmp(p, "again") != 0); }
    CHECK(mprotect(p, PAGE, PROT_READ) == 0 && keeps(p) && mprotect(p, PAGE, RW) == 0 && strcpy(p, "mine"));
    CHECK(waitpid(child, &status, 0) == child && status == 0 && !strcmp(p, "mine"));
    munmap(p, 4 * PAGE);

    /* Which pages have memory? */
    unsigned char there[3] = { 9, 9, 9 };
    p = mmap(NULL, 3 * PAGE, RW, ANON, -1, 0);
    p[PAGE] = 1;
    CHECK(mincore(p, 3 * PAGE, there) == 0 && !(there[0] & 1) && (there[1] & 1) && !(there[2] & 1));
    CHECK(munmap(p + 2 * PAGE, PAGE) == 0 && mincore(p, 3 * PAGE, there) == -1 && errno == ENOMEM);
    CHECK(mincore(p, (size_t)-1, there) == -1 && errno == ENOMEM);
    munmap(p, 2 * PAGE);

    /* The program itself, its data and its heap */
    CHECK(keeps((char *)constant) && !strcmp(constant, "constant") && keeps((char *)(uintptr_t)read_only_memory));
    strcpy(data + PAGE, "middle");
    CHECK(mprotect(data + PAGE, PAGE, PROT_READ) == 0 && keeps(data + PAGE));
    data[0] = 'D'; data[2 * PAGE] = 'x';
    CHECK(mprotect(data + PAGE, PAGE, RW) == 0 && strcpy(data + PAGE, "Middle"));

    /* A file in memory that is opened again, for reading only */
    int f = memfd_create("ro", MFD_CLOEXEC), again;
    char path[40];
    snprintf(path, sizeof path, "/proc/self/fd/%d", f);
    CHECK(f >= 0 && ftruncate(f, PAGE) == 0 && (again = open(path, O_RDONLY | O_CLOEXEC)) >= 0);
    CHECK((fcntl(again, F_GETFL) & O_ACCMODE) == O_RDONLY && (fcntl(f, F_GETFL) & O_ACCMODE) == O_RDWR);
    CHECK(mmap(NULL, PAGE, RW, MAP_SHARED, again, 0) == MAP_FAILED && errno == EACCES && write(again, "x", 1) == -1);
    char *w = mmap(NULL, PAGE, RW, MAP_SHARED, f, 0), *r = mmap(NULL, PAGE, PROT_READ, MAP_SHARED, again, 0);
    CHECK(w != MAP_FAILED && r != MAP_FAILED && r[0] == 0);
    w[0] = 'w';
    CHECK(r[0] == 'w' && keeps(r));
    munmap(w, PAGE); munmap(r, PAGE); close(f); close(again);
}

/* Programs count their threads by the links of this directory. */
static void *waits(void *p) { char c; return (void *)read(*(int *)p, &c, 1); }
static void thread_directory(void)
{
    struct stat st;
    int p[2];
    pthread_t t;
    CHECK(stat("/proc/self/task/", &st) == 0 && st.st_nlink == 3);
    CHECK(pipe(p) == 0 && pthread_create(&t, 0, waits, p) == 0);
    CHECK(stat("/proc/self/task/", &st) == 0 && st.st_nlink == 4);
    CHECK(write(p[1], "x", 1) == 1 && pthread_join(t, 0) == 0);
    close(p[0]); close(p[1]);
}

/* OxideOS's own calls take the same addresses as those of Linux. A bad one must
 * not stop the system. */
static long own_call(long n, long a, long b, long c)
{
#ifdef __aarch64__
    register long x8 asm("x8") = n, r asm("x0") = a, x1 asm("x1") = b, x2 asm("x2") = c;
    asm volatile("svc #1" : "+r"(r) : "r"(x8), "r"(x1), "r"(x2) : "memory");
#else
    long r;
    asm volatile("int $0x80" : "=a"(r) : "a"(n), "D"(a), "S"(b), "d"(c) : "memory", "rcx", "r8", "r9", "r10", "r11");
#endif
    return r;
}
static void bad_addresses(void)
{
    const long bad[] = { 0x10000000010, 0xFFFF800000100000 };
    int s = socket(AF_INET, SOCK_STREAM, 0), p[2];
    CHECK(s >= 0 && pipe(p) == 0 && write(p[1], "12345678", 8) == 8);
    for (int i = 0; i < 2; i++) {
        long list[2] = { bad[i], 8 };
        CHECK(own_call(42, s, bad[i], 16) == -EFAULT);
        CHECK(own_call(19, p[0], (long)list, 1) == -EFAULT && own_call(20, p[1], (long)list, 1) == -EFAULT);
        CHECK(own_call(5, p[0], bad[i], 0) < 0 && own_call(63, bad[i], 0, 0) == -EFAULT && own_call(228, 1, bad[i], 0) == -EFAULT);
        CHECK(syscall(SYS_fstat, p[0], bad[i]) == -1 && syscall(SYS_uname, bad[i]) == -1 && syscall(SYS_readv, p[0], list, 1) == -1);
    }
    close(s); close(p[0]); close(p[1]);
}

/* OxideOS's shared memory stays as it is, whoever ends while using it. */
static void segment(void)
{
    long id = own_call(29, 0x53484D, 3 * 4096, 0);
    long *at = (long *)own_call(30, id, 0, 0);
    CHECK(id >= 0 && (long)at > 0);
    if (id < 0 || (long)at <= 0) return;
    at[0] = 100; at[512] = 101; at[1024] = 102; at[1] = 0;
    for (int round = 0; round < 5; round++) {
        int child = fork();
        if (!child) { int other = fork(); if (!other) { at[1]++; _exit(0); } waitpid(other, 0, 0); _exit(0); }
        CHECK(waitpid(child, 0, 0) == child);
        long *new = mmap(0, 64 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        for (int i = 0; i < 64; i++) new[i * 512] = -1;
        CHECK(at[0] == 100 && at[512] == 101 && at[1024] == 102);
        munmap(new, 64 * 4096);
    }
    CHECK(at[1] == 5);
    CHECK(own_call(67, (long)at, 0, 0) == 0 && own_call(67, (long)at, 0, 0) < 0);
}

static void giving_back(void)
{
    char *p = mmap(NULL, 64 * PAGE, RW, ANON, -1, 0);
    memset(p, 7, 64 * PAGE);
    CHECK(madvise(p + PAGE, 2 * PAGE, MADV_DONTNEED) == 0);
    CHECK(p[0] == 7 && p[PAGE] == 0 && p[2 * PAGE] == 0 && p[3 * PAGE] == 7);
    CHECK(munmap(p + 10 * PAGE, PAGE) == 0);
    CHECK(FAULTS(*(volatile char *)(p + 10 * PAGE)) && p[9 * PAGE] == 7 && p[11 * PAGE] == 7);
    munmap(p, 64 * PAGE);
}

static void moving(void)
{
    char *p = mmap(NULL, 8 * PAGE, RW, ANON, -1, 0);
    for (int i = 0; i < 8; i++) p[i * PAGE] = i + 1;
    /* In the way, so that it has to move */
    mmap(p + 8 * PAGE, PAGE, RW, ANON | MAP_FIXED_NOREPLACE, -1, 0);
    errno = 0;
    CHECK(mremap(p, 8 * PAGE, 100 * PAGE, 0) == MAP_FAILED && errno == ENOMEM);
    char *q = mremap(p, 8 * PAGE, 100 * PAGE, MREMAP_MAYMOVE);
    CHECK(q != MAP_FAILED);
    for (int i = 0; i < 8; i++) CHECK(q[i * PAGE] == i + 1);
    CHECK(q[99 * PAGE] == 0);
    CHECK(q == p || FAULTS(*(volatile char *)p));
    CHECK(mremap(q, 100 * PAGE, 4 * PAGE, 0) == q && q[3 * PAGE] == 4 && FAULTS(*(volatile char *)(q + 4 * PAGE)));
    munmap(q, 4 * PAGE);
}

static void files(void)
{
    const char *name = "/home/vmtest.dat";
    char buf[16] = "", *shared, *private;
    int fd = open(name, O_RDWR | O_CREAT | O_TRUNC, 0644);
    CHECK(fd >= 0);
    for (int i = 0; i < 20; i++) { char page[PAGE]; memset(page, 'a' + i, PAGE); CHECK(write(fd, page, PAGE) == (long)PAGE); }
    shared  = mmap(NULL, 20 * PAGE, RW, MAP_SHARED, fd, 0);
    private = mmap(NULL, 10 * PAGE, RW, MAP_PRIVATE, fd, 10 * PAGE);
    CHECK(shared != MAP_FAILED && private != MAP_FAILED);
    CHECK(shared[0] == 'a' && shared[19 * PAGE] == 't' && private[0] == 'k');
    memcpy(shared + 3 * PAGE, "written", 7);
    private[0] = 'P';
    CHECK(shared[10 * PAGE] == 'k');
    /* What is in memory is what `read` finds, and the other way round. */
    CHECK(pread(fd, buf, 7, 3 * PAGE) == 7 && !memcmp(buf, "written", 7));
    CHECK(pwrite(fd, "through", 7, 5 * PAGE) == 7 && !memcmp(shared + 5 * PAGE, "through", 7));
    pid_t child = fork();
    if (!child) { shared[7 * PAGE] = 'C'; private[1] = 'C'; _exit(0); }
    waitpid(child, NULL, 0);
    CHECK(shared[7 * PAGE] == 'C' && private[1] == 'k' && private[0] == 'P');
    CHECK(msync(shared, 20 * PAGE, MS_SYNC) == 0);
    munmap(shared, 20 * PAGE);
    munmap(private, 10 * PAGE);
    close(fd);
    fd = open(name, O_RDONLY);
    CHECK(pread(fd, buf, 7, 3 * PAGE) == 7 && !memcmp(buf, "written", 7));
    CHECK(pread(fd, buf, 1, 7 * PAGE) == 1 && buf[0] == 'C');
    CHECK(pread(fd, buf, 1, 10 * PAGE) == 1 && buf[0] == 'k');
    close(fd);

    struct kernel_statx x;
    struct stat s;
    CHECK(kernel_statx(AT_FDCWD, name, 0, 0x7ff /* the basic ones */, &x) == 0 && stat(name, &s) == 0);
    CHECK(x.stx_size == 20 * PAGE && x.stx_ino == s.st_ino && x.stx_mode == s.st_mode && x.stx_mtime.tv_sec == s.st_mtime);
    CHECK(unlink(name) == 0 && kernel_statx(AT_FDCWD, name, 0, 0x200 /* the size */, &x) == -1 && errno == ENOENT);
}

static void sharing(void)
{
    int *p = mmap(NULL, 4 * PAGE, RW, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    int *mine = mmap(NULL, 4 * PAGE, RW, ANON, -1, 0);
    p[0] = mine[0] = 1;
    pid_t child = fork();
    if (!child) { p[0]++; p[3 * PAGE / 4] = 9; mine[0]++; _exit(mine[0] == 2 ? 0 : 1); }
    siginfo_t info = { 0 };
    CHECK(waitid(P_PID, child, &info, WEXITED) == 0);
    CHECK(info.si_pid == child && info.si_code == CLD_EXITED && info.si_status == 0);
    CHECK(p[0] == 2 && p[3 * PAGE / 4] == 9 && mine[0] == 1);
    munmap(p, 4 * PAGE);
    munmap(mine, 4 * PAGE);
}

static int deep(int n) { volatile char room[8192]; room[0] = n; return n ? deep(n - 1) + room[0] - (char)n : 0; }

static void stack(void)
{
    struct rlimit r;
    CHECK(getrlimit(RLIMIT_STACK, &r) == 0 && r.rlim_cur >= 8 << 20);
    CHECK(deep(900) == 0); /* 7 MB of it */
}

/* The GS register belongs to the thread; WebAssembly in Firefox needs it. */
static void *own_gs(void *arg)
{
#ifndef __aarch64__
    uint64_t mine[2] = { (uintptr_t)arg, 0 }, seen, base;
    CHECK(syscall(SYS_arch_prctl, 0x1001, mine) == 0);
    for (int i = 0; i < 20; i++) {
        usleep(1000);
        __asm__ volatile("mov %%gs:0, %0" : "=r"(seen));
        CHECK(seen == (uintptr_t)arg);
    }
    CHECK(syscall(SYS_arch_prctl, 0x1004, &base) == 0 && base == (uintptr_t)mine);
#endif
    return NULL;
}

static pthread_barrier_t all_here;
static void *wait_for_all(void *arg) { pthread_barrier_wait(&all_here); return arg; }

static void threads(void)
{
    enum { MANY = 400 };
    pthread_t t[MANY];
    pthread_attr_t small;
    void *result;
    int made = 0;
    for (long i = 0; i < 8; i++) pthread_create(&t[i], NULL, own_gs, (void *)(i + 100));
    for (int i = 0; i < 8; i++) pthread_join(t[i], NULL);

    pthread_attr_init(&small);
    pthread_attr_setstacksize(&small, 32768);
    pthread_barrier_init(&all_here, NULL, MANY + 1);
    for (long i = 0; i < MANY; i++) made += pthread_create(&t[i], &small, wait_for_all, (void *)i) == 0;
    CHECK(made == MANY);
    if (made != MANY) _exit(1); /* the others wait for ever */
    pthread_barrier_wait(&all_here);
    for (long i = 0; i < MANY; i++) CHECK(pthread_join(t[i], &result) == 0 && result == (void *)i);

    char name[16] = "";
    CHECK(prctl(PR_SET_NAME, "renamed") == 0 && prctl(PR_GET_NAME, name) == 0 && !strcmp(name, "renamed"));
}

static void internet_sockets(void)
{
    struct sockaddr_in a = { .sin_family = AF_INET };
    socklen_t len = sizeof a;
    char byte;
    int kind = 0, other, s = socket(AF_INET, SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    CHECK(s >= 0 && s < 100); /* a descriptor like all others */
    CHECK(fcntl(s, F_GETFL) & O_NONBLOCK && fcntl(s, F_GETFD) == FD_CLOEXEC);
    CHECK(bind(s, (void *)&a, sizeof a) == 0);
    CHECK(getsockname(s, (void *)&a, &len) == 0 && a.sin_port != 0);
    CHECK(recv(s, &byte, 1, 0) == -1 && errno == EAGAIN);
    struct pollfd p = { s, POLLIN | POLLOUT, 0 };
    CHECK(poll(&p, 1, 0) == 1 && p.revents == POLLOUT);
    other = dup(s);
    CHECK(close(s) == 0 && fcntl(s, F_GETFD) == -1);
    len = sizeof kind;
    CHECK(getsockopt(other, SOL_SOCKET, SO_TYPE, &kind, &len) == 0 && kind == SOCK_DGRAM);
    CHECK(close(other) == 0);
    for (int i = 0; i < 300; i++) { s = socket(AF_INET, SOCK_STREAM, 0); CHECK(s >= 0); close(s); }
    int fd = open("/etc/resolv.conf", O_RDONLY);
    char text[12] = "";
    CHECK(fd >= 0 && read(fd, text, 11) == 11 && !strcmp(text, "nameserver "));
    close(fd);
}

#ifdef __x86_64__
#include <cpuid.h>
/* Fill all AVX registers with a number, and count those that have another one. */
__attribute__((target("avx"), noinline)) static void ymm_fill(uint64_t n) {
    uint64_t v[4] = { n, n + 1, n + 2, n + 3 };
#define EACH(X) X(0) X(1) X(2) X(3) X(4) X(5) X(6) X(7) X(8) X(9) X(10) X(11) X(12) X(13) X(14) X(15)
#define FILL(r) "vmovdqu (%0), %%ymm" #r "\n"
    __asm__ volatile(EACH(FILL) :: "r"(v) : "memory");
}
/* Only this, so that the compiler has no use for the registers before they are stored. */
__attribute__((target("avx"), noinline)) static void ymm_show(uint64_t (*v)[4]) {
#define SHOW(r) "vmovdqu %%ymm" #r ", 32*" #r "(%0)\n"
    __asm__ volatile(EACH(SHOW) :: "r"(v) : "memory");
}
static uint64_t shown[16][4];
static int ymm_wrong(uint64_t n) {
    int wrong = 0;
    ymm_show(shown);
    for (int r = 0; r < 16; r++) for (int i = 0; i < 4; i++) wrong += shown[r][i] != n + i;
    return wrong;
}
static void ymm_handler(int s) { (void)s; ymm_fill(7); }
/* Several processes at once, each with values of its own, and signals. */
static void avx(void)
{
    unsigned a, b, c, d, low = 0, high;
    __cpuid(1, a, b, c, d);
    if (c >> 27 & 1) __asm__ volatile("xgetbv" : "=a"(low), "=d"(high) : "c"(0));
    if (!(c >> 28 & 1) || (low & 6) != 6) { puts("  no AVX here"); return; }
    signal(SIGUSR1, ymm_handler);
    for (int p = 1; p <= 4; p++) if (!fork()) {
        int wrong = 0;
        for (int round = 0; round < 60; round++) {
            uint64_t n = p * 1000000ull + round * 10;
            ymm_fill(n);
            /* Longer than a time slice, now and then. No library calls: they may use the registers. */
            for (volatile int i = 0; i < 400000; i++) {}
            if (round % 8 == 0) { long r; __asm__ volatile("syscall" : "=a"(r) : "0"(62L), "D"((long)getpid()), "S"((long)SIGUSR1) : "rcx", "r11", "memory"); }
            wrong += ymm_wrong(n);
        }
        _exit(wrong != 0);
    }
    for (int p = 0; p < 4; p++) { int status = -1; wait(&status); CHECK(status == 0); }
    signal(SIGUSR1, SIG_DFL);
}
#else
static void avx(void) {}
#endif

/* Every start finds the stack, the heap and what mmap gives at other addresses. */
static void addresses(void)
{
    enum { RUNS = 6 };
    unsigned long seen[RUNS][3];
    for (int run = 0; run < RUNS; run++) {
        int ends[2];
        CHECK(pipe(ends) == 0);
        if (fork() == 0) {
            dup2(ends[1], 1);
            execl("/proc/self/exe", "vmtest", "addresses", (char *)NULL);
            _exit(1);
        }
        close(ends[1]);
        CHECK(read(ends[0], seen[run], sizeof seen[run]) == sizeof seen[run]);
        close(ends[0]);
        wait(NULL);
        for (int before = 0; before < run; before++)
            for (int n = 0; n < 3; n++) CHECK(seen[run][n] != seen[before][n]);
    }
}

static int say_addresses(void)
{
    unsigned long mine[3] = {
        (unsigned long)mine & ~4095ul, (unsigned long)syscall(SYS_brk, 0),
        (unsigned long)mmap(NULL, 4096, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0),
    };
    return write(1, mine, sizeof mine) != sizeof mine;
}

int main(int argc, char **argv)
{
    if (argc > 1 && !strcmp(argv[1], "addresses")) return say_addresses();
    setvbuf(stdout, NULL, _IONBF, 0);
    signal(SIGSEGV, fault);
    signal(SIGBUS, fault);
    RUN(reservations());
    RUN(read_only_memory());
    RUN(thread_directory());
    RUN(bad_addresses());
    RUN(segment());
    RUN(giving_back());
    RUN(moving());
    RUN(files());
    RUN(sharing());
    RUN(stack());
    RUN(threads());
    RUN(internet_sockets());
    RUN(avx());
    RUN(addresses());
    puts(failures ? "vmtest: FAILED" : "vmtest: ALL OK");
    return failures != 0;
}
