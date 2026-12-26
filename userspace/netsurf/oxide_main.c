/*
 * Start-up of NetSurf on OxideOS: a large stack, and NetSurf's own files
 * (style sheets, messages, pages), which travel inside the program and are
 * put into the in-memory /tmp where NetSurf can open them.
 */
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#define STACK (8 * 1024 * 1024)
#define DIR "/tmp/netsurf"

extern const struct { const char *name; const uint8_t *data, *end; } oxide_files[];

int netsurf_main(int argc, char **argv);

static int g_argc;
static char **g_argv;

static void start(void)
{
    exit(netsurf_main(g_argc, g_argv));
}

static void put_files(void)
{
    char path[128];
    mkdir(DIR, 0755);
    for (int i = 0; oxide_files[i].name; i++) {
        size_t n = oxide_files[i].end - oxide_files[i].data;
        struct stat st;
        snprintf(path, sizeof path, DIR "/%s", oxide_files[i].name);
        if (stat(path, &st) == 0 && (size_t)st.st_size == n) continue;
        int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
        if (fd < 0 || write(fd, oxide_files[i].data, n) != (ssize_t)n)
            fprintf(stderr, "netsurf: cannot write %s\n", path);
        if (fd >= 0) close(fd);
    }
}

int main(int argc, char **argv)
{
    /* OxideOS gives a program 256 KB of stack; page layout recurses deeper. */
    char *stack = mmap(NULL, STACK, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (stack == MAP_FAILED) { fprintf(stderr, "netsurf: no memory for the stack\n"); return 1; }
    g_argc = argc;
    g_argv = argv;
    put_files();
    setenv("HOME", "/root", 0);
    setenv("NETSURFRES", DIR, 1);
    mkdir("/root", 0755);
    mkdir("/root/.netsurf", 0700);
    __asm__ volatile("mov %0, %%rsp\n xor %%ebp, %%ebp\n call *%1"
                     : : "r"(stack + STACK - 64), "r"(start) : "memory");
    __builtin_unreachable();
}
