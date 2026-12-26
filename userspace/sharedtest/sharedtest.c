/* sharedtest.c: shared libraries on OxideOS, through musl's dynamic linker.
 *
 * It is dynamically linked itself. The test library, a plugin and two programs
 * that use the library are inside this file; they are written to /tmp first,
 * so the test needs no disk. Exits with the number of failed checks. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

static int failed;
#define CHECK(name, cond) do { \
    int ok_ = (cond); \
    failed += !ok_; \
    printf("%s %s\n", ok_ ? "ok  " : "FAIL", name); \
    fflush(stdout); \
} while (0)

#define EMBED(name, file) \
    __asm__(".section .rodata\n" #name ": .incbin \"" file "\"\n" #name "_end:\n.previous\n"); \
    extern const char name[] __attribute__((visibility("hidden"))); \
    extern const char name##_end[] __attribute__((visibility("hidden")))

EMBED(lib_file,    "libshared.so");
EMBED(plugin_file, "libplugin.so");
EMBED(pie_file,    "prog-pie");
EMBED(fixed_file,  "prog-fixed");

static int put(const char *path, const char *data, const char *end) {
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0755);
    if (fd < 0) return 0;
    int ok = write(fd, data, end - data) == end - data;
    close(fd);
    return ok;
}

/* Exit status of a program, or -1 if it did not exit by itself. */
static int run(const char *path, char *const argv[]) {
    int status, pid = fork();
    if (pid == 0) { execv(path, argv); _exit(errno == ENOENT ? 99 : 98); }
    if (pid < 0 || waitpid(pid, &status, 0) != pid || !WIFEXITED(status)) return -1;
    return WEXITSTATUS(status);
}

static void test_mmap(void) {
    static char want[3 * 4096 + 100];
    for (size_t i = 0; i < sizeof want; i++) want[i] = i * 31 + i / 4096;
    put("/tmp/map", want, want + sizeof want);
    int fd = open("/tmp/map", O_RDONLY | O_CLOEXEC);

    char *m = mmap(NULL, sizeof want, PROT_READ, MAP_PRIVATE, fd, 0);
    CHECK("map a file", m != MAP_FAILED && !memcmp(m, want, sizeof want));
    CHECK("zeros after its end", m[sizeof want] == 0 && m[4 * 4096 - 1] == 0);
    char *n = mmap(NULL, 4196, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 2 * 4096);
    CHECK("map from an offset", n != MAP_FAILED && !memcmp(n, want + 2 * 4096, 4196));
    n[0] = ~n[0];
    char byte = 0;
    CHECK("changes stay private", pread(fd, &byte, 1, 2 * 4096) == 1 && byte == want[2 * 4096]);
    CHECK("the file position stays", lseek(fd, 0, SEEK_CUR) == 0);

    void *r = mmap(m + 4096, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_FIXED | MAP_ANONYMOUS, -1, 0);
    CHECK("MAP_FIXED replaces one page", r == m + 4096 && m[4096] == 0 && m[8191] == 0
        && m[4095] == want[4095] && m[8192] == want[8192]);
    r = mmap(m, 4096, PROT_READ, MAP_PRIVATE | MAP_FIXED_NOREPLACE | MAP_ANONYMOUS, -1, 0);
    CHECK("MAP_FIXED_NOREPLACE does not", r == MAP_FAILED && errno == EEXIST);
    r = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    CHECK("writable shared mapping refused", r == MAP_FAILED && errno == ENODEV);
    close(fd);
    r = mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, fd, 0);
    CHECK("closed file refused", r == MAP_FAILED && errno == EBADF);
    munmap(m, sizeof want);
    munmap(n, 4196);

    /* mov eax, 42; ret */
    static const unsigned char code[] = { 0xb8, 42, 0, 0, 0, 0xc3 };
    char *c = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    memcpy(c, code, sizeof code);
    int status = 0, pid = fork();
    if (pid == 0) { ((int (*)(void))c)(); _exit(0); }
    waitpid(pid, &status, 0);
    CHECK("data cannot run as code", WIFSIGNALED(status) && WTERMSIG(status) == SIGSEGV);
    mprotect(c, 4096, PROT_READ | PROT_EXEC);
    CHECK("until mprotect allows it", ((int (*)(void))c)() == 42);
    munmap(c, 4096);
}

static volatile int stop;
static void *spin(void *arg) {
    while (!stop) usleep(1000);
    return (char *)arg + 1;
}

static void test_dlopen(void) {
    /* Opening a library also has to work with a second thread around. */
    pthread_t other;
    CHECK("start a thread", !pthread_create(&other, NULL, spin, "thread"));
    void *plugin = dlopen("/tmp/libplugin.so", RTLD_NOW);
    if (!plugin) printf("     %s\n", dlerror());
    CHECK("dlopen a plugin and the library it needs", plugin != NULL);
    if (!plugin) return;
    int (*count)(void)        = (int (*)(void))dlsym(plugin, "plugin_count");
    int (*area)(int, int)     = (int (*)(int, int))dlsym(plugin, "plugin_area");
    CHECK("dlsym", count && area && area(6, 4) == 12);

    void *lib = dlopen("/tmp/libshared.so", RTLD_LAZY);
    int (*next)(void) = lib ? (int (*)(void))dlsym(lib, "next_count") : NULL;
    CHECK("the library is there only once", next && count() == 1 && next() == 2 && count() == 3);
    int *constructed = dlsym(lib, "constructed"), *per_thread = dlsym(lib, "per_thread");
    CHECK("its constructor ran once", constructed && *constructed == 42);
    CHECK("its thread-local variable", per_thread && *per_thread == 7);
    CHECK("missing symbol", !dlsym(lib, "no_such_symbol") && dlerror());
    CHECK("missing library", !dlopen("libnothere.so", RTLD_NOW) && dlerror());
    CHECK("not a library", !dlopen("/tmp/map", RTLD_NOW) && dlerror());
    Dl_info info;
    CHECK("dladdr", dladdr((void *)next, &info) && info.dli_sname && !strcmp(info.dli_sname, "next_count"));
    dlclose(plugin);
    stop = 1;
    void *result = NULL;
    CHECK("the thread is fine", !pthread_join(other, &result) && !strcmp(result, "hread"));
}

int main(void) {
    printf("sharedtest: shared libraries\n");
    if (!put("/tmp/libshared.so", lib_file, lib_file_end) || !put("/tmp/libplugin.so", plugin_file, plugin_file_end)
        || !put("/tmp/prog-pie", pie_file, pie_file_end) || !put("/tmp/prog-fixed", fixed_file, fixed_file_end)) {
        printf("sharedtest: cannot write to /tmp\n");
        return 1;
    }
    test_mmap();
    test_dlopen();

    CHECK("program at any address", run("/tmp/prog-pie", (char *[]){ "prog", "a", "b", NULL }) == 43);
    CHECK("program at a fixed address, library found next to it", run("/tmp/prog-fixed", (char *[]){ "prog", NULL }) == 41);
    CHECK("move the library", !mkdir("/tmp/elsewhere", 0755)
        && !rename("/tmp/libshared.so", "/tmp/elsewhere/libshared.so"));
    setenv("LD_LIBRARY_PATH", "/tmp/elsewhere", 1);
    CHECK("LD_LIBRARY_PATH reaches a program", run("/tmp/prog-pie", (char *[]){ "prog", NULL }) == 41);
    unlink("/tmp/elsewhere/libshared.so");
    rmdir("/tmp/elsewhere");
    CHECK("program whose library is missing", run("/tmp/prog-pie", (char *[]){ "prog", NULL }) == 127);

    static const char *const files[] = { "/tmp/map", "/tmp/libplugin.so", "/tmp/prog-pie", "/tmp/prog-fixed" };
    for (size_t i = 0; i < sizeof files / sizeof *files; i++) unlink(files[i]);
    if (failed) printf("sharedtest: %d FAILED\n", failed);
    else        printf("sharedtest: ALL OK\n");
    return failed;
}
