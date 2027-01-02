/* waylandtest: a small Wayland program for tools/test-wayland.py. It speaks the
 * protocol itself and prints what it is told.
 *
 *   waylandtest       a window with a green square on it (a subsurface); the right
 *                     mouse button opens a red menu, c copies, v pastes, m maximizes, q ends
 *   waylandtest bad   requests that break the rules, each of which must only end
 *                     the connection it came from
 *   waylandtest film  a large window with a new picture as often as the desktop takes one,
 *                     and what another process gets done meanwhile, in system calls
 *   waylandtest copies  programs that are killed while the kernel copies their pictures into
 *                     a window, and while another thread gives back their memory
 */
#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

enum { DISPLAY = 1, REGISTRY, SYNC, COMPOSITOR, SUBCOMPOSITOR, SHM, SEAT, WM, DATA, OUTPUT, DEVICE,
       POINTER, KEYBOARD, SURFACE, XDG, TOP, CHILD, SUB, POOL, FIRST_FREE = 100 };

#define BLUE  0xFF2060A0u
#define GREEN 0xFF20C040u
#define RED   0xFFC03020u
#define POOL_SIZE (16 << 20)

static int sock;
static uint32_t next_id = FIRST_FREE, *pixels, offer, ptr_x, ptr_y;
static uint32_t source; /* what was copied last */
static uint32_t menu, menu_xdg, menu_popup;
static int width = 400, height = 300, frames, drawn, done;
static uint32_t frame_cb;
static uint32_t film[2]; /* its pictures, in turn */
static int shown;

static void die(const char *what) { printf("waylandtest: FAILED: %s (%s)\n", what, strerror(errno)); exit(1); }

static int dial(void) {
    struct sockaddr_un a = { .sun_family = AF_UNIX };
    snprintf(a.sun_path, sizeof a.sun_path, "%s/%s", getenv("XDG_RUNTIME_DIR"), getenv("WAYLAND_DISPLAY"));
    int s = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (s < 0 || connect(s, (void *)&a, sizeof a)) die("connect");
    return s;
}

/* n words of arguments; fd < 0: none */
static void put(uint32_t object, uint16_t opcode, const uint32_t *args, int n, int fd) {
    uint32_t m[64] = { object, (uint32_t)(8 + 4 * n) << 16 | opcode };
    memcpy(m + 2, args, 4 * n);
    struct iovec iov = { m, 8 + 4 * n };
    char c[CMSG_SPACE(4)] = { 0 };
    struct msghdr h = { .msg_iov = &iov, .msg_iovlen = 1 };
    if (fd >= 0) {
        h.msg_control = c; h.msg_controllen = sizeof c;
        struct cmsghdr *cm = CMSG_FIRSTHDR(&h);
        cm->cmsg_level = SOL_SOCKET; cm->cmsg_type = SCM_RIGHTS; cm->cmsg_len = CMSG_LEN(4);
        memcpy(CMSG_DATA(cm), &fd, 4);
    }
    if (sendmsg(sock, &h, MSG_NOSIGNAL) < 0 && errno != EPIPE) die("send");
}
#define SEND(object, opcode, ...) do { uint32_t a_[] = { 0, ##__VA_ARGS__ }; \
    put(object, opcode, a_ + 1, sizeof a_ / 4 - 1, -1); } while (0)

/* A string and then up to two more words */
static void put_string(uint32_t object, uint16_t opcode, const uint32_t *before, int nb, const char *s,
                       const uint32_t *after, int na, int fd) {
    uint32_t a[40] = { 0 };
    int len = strlen(s) + 1, n = 0;
    while (nb--) a[n++] = *before++;
    a[n++] = len; memcpy(a + n, s, len); n += (len + 3) / 4;
    while (na--) a[n++] = *after++;
    put(object, opcode, a, n, fd);
}

static void want(uint32_t name, const char *interface, uint32_t version, uint32_t id) {
    put_string(REGISTRY, 0, &name, 1, interface, (uint32_t[]){ version, id }, 2, -1);
}

static uint32_t picture(int at, int w, int h, uint32_t colour) {
    uint32_t id = next_id++;
    for (int i = 0; i < w * h; i++) pixels[at / 4 + i] = colour;
    SEND(POOL, 0, id, at, w, h, w * 4, 0);
    return id;
}

static void show(uint32_t surface, uint32_t buffer) {
    SEND(surface, 1, buffer, 0, 0);
    SEND(surface, 2, 0, 0, 0x7FFFFFFF, 0x7FFFFFFF);
    SEND(surface, 6);
    SEND(buffer, 0);
}

static void draw(void) {
    if (width * height * 4 > POOL_SIZE - (1 << 20)) die("window too large");
    show(SURFACE, picture(1 << 20, width, height, BLUE));
    drawn = 1;
}

static void open_menu(uint32_t serial) {
    uint32_t p = next_id++;
    menu = next_id++; menu_xdg = next_id++; menu_popup = next_id++;
    SEND(COMPOSITOR, 0, menu);
    SEND(WM, 2, menu_xdg, menu);
    SEND(WM, 1, p);
    SEND(p, 1, 120, 160);
    SEND(p, 2, ptr_x, ptr_y, 1, 1);
    SEND(p, 3, 8); SEND(p, 4, 8);   /* bottom right */
    SEND(p, 5, 1 | 2 | 4 | 8);      /* may slide and flip */
    SEND(menu_xdg, 2, menu_popup, XDG, p);
    SEND(p, 0);
    SEND(menu_popup, 1, SEAT, serial);
    SEND(menu, 6);
}

static void close_menu(void) {
    if (!menu) return;
    SEND(menu_popup, 0); SEND(menu_xdg, 0); SEND(menu, 0);
    menu = 0;
}

static const char *name(uint32_t surface) {
    return surface == SURFACE ? "window" : surface == CHILD ? "square" : surface == menu ? "menu" : "?";
}

static void paste(void) {
    int p[2]; char buf[256];
    if (!offer) { printf("waylandtest: nothing to paste\n"); return; }
    if (pipe(p)) die("pipe");
    put_string(offer, 1, 0, 0, "text/plain;charset=utf-8", 0, 0, p[1]);
    close(p[1]);
    int n = 0, r;
    while ((r = read(p[0], buf + n, sizeof buf - 1 - n)) > 0) n += r;
    close(p[0]); buf[n] = 0;
    printf("waylandtest: pasted '%s'\n", buf);
}

static void event(uint32_t object, uint16_t opcode, uint32_t *a, int len, int *fd) {
    static uint32_t globals_seen, last_menu_serial;
    if (object == DISPLAY && opcode == 0) { printf("waylandtest: FAILED: error %u at %u: %s\n", a[1], a[0], (char *)(a + 3)); exit(1); }
    else if (object == REGISTRY && opcode == 0) {
        const char *i = (char *)(a + 2);
        static const struct { const char *name; uint32_t version, id; } wanted[] = {
            { "wl_compositor", 5, COMPOSITOR }, { "wl_subcompositor", 1, SUBCOMPOSITOR }, { "wl_shm", 1, SHM },
            { "wl_seat", 7, SEAT }, { "xdg_wm_base", 5, WM }, { "wl_data_device_manager", 3, DATA }, { "wl_output", 4, OUTPUT } };
        for (int k = 0; k < 7; k++) if (!strcmp(i, wanted[k].name)) { want(a[0], i, wanted[k].version, wanted[k].id); globals_seen |= 1u << k; }
    } else if (object == SYNC) {
        if (globals_seen != 127) die("globals missing");
        done = 1;
    } else if (object == OUTPUT && opcode == 1) printf("waylandtest: screen %ux%u\n", a[1], a[2]);
    else if (object == WM && opcode == 0) SEND(WM, 3, a[0]);
    else if (object == KEYBOARD) {
        if (opcode == 0) {
            char *t = mmap(0, a[1], PROT_READ, MAP_PRIVATE, *fd, 0);
            if (t == MAP_FAILED || strncmp(t, "xkb_keymap {", 12) || t[a[1] - 1]) die("keymap");
            printf("waylandtest: keymap ok\n");
        } else if (opcode == 1) printf("waylandtest: keyboard enters %s\n", name(a[1]));
        else if (opcode == 2) printf("waylandtest: keyboard leaves %s\n", name(a[1]));
        else if (opcode == 4) printf("waylandtest: modifiers %u locked %u\n", a[1], a[3]);
        else if (opcode == 3) {
            printf("waylandtest: key %u %s\n", a[2], a[3] ? "down" : "up");
            if (!a[3]) return;
            if (a[2] == 16) { printf("waylandtest: ends\n"); exit(0); }
            if (a[2] == 46) {
                source = next_id++;
                SEND(DATA, 0, source);
                put_string(source, 0, 0, 0, "text/plain;charset=utf-8", 0, 0, -1);
                SEND(DEVICE, 1, source, a[0]);
            }
            if (a[2] == 47) paste();
            if (a[2] == 50) SEND(TOP, 9);
        }
    } else if (object == POINTER) {
        if (opcode == 0) { ptr_x = a[2] / 256; ptr_y = a[3] / 256; printf("waylandtest: pointer enters %s at %u,%u\n", name(a[1]), ptr_x, ptr_y); }
        if (opcode == 1) printf("waylandtest: pointer leaves %s\n", name(a[1]));
        if (opcode == 2) { ptr_x = a[1] / 256; ptr_y = a[2] / 256; }
        if (opcode == 4) printf("waylandtest: wheel %d\n", (int)a[2] / 256);
        if (opcode == 3) {
            printf("waylandtest: button %u %s at %u,%u\n", a[2], a[3] ? "down" : "up", ptr_x, ptr_y);
            if (a[2] == 0x111 && a[3]) { close_menu(); last_menu_serial = a[0]; open_menu(last_menu_serial); }
        }
    } else if (object == DEVICE && opcode == 5) offer = a[0];
    else if (source && object == source && opcode == 1) {
        if (write(*fd, "from waylandtest", 16) != 16) die("write to the clipboard");
        printf("waylandtest: copied\n");
    } else if (source && object < source && object >= FIRST_FREE && opcode == 2) {
        printf("waylandtest: copy replaced\n");
        SEND(object, 1);
    } else if (object == TOP && opcode == 0) {
        if (a[0] && a[1]) { if ((int)a[0] != width || (int)a[1] != height) drawn = 0; width = a[0]; height = a[1]; }
        printf("waylandtest: configure %ux%u states", a[0], a[1]);
        for (uint32_t i = 0; i < a[2] / 4; i++) printf(" %u", a[3 + i]);
        printf("\n");
    } else if (object == TOP && opcode == 1) { printf("waylandtest: asked to close\n"); exit(0); }
    else if (object == XDG) {
        SEND(XDG, 4, a[0]);
        if (!drawn) draw(); else SEND(SURFACE, 6);
    } else if (menu && object == menu_popup && opcode == 0) printf("waylandtest: menu at %d,%d size %ux%u\n", (int)a[0], (int)a[1], a[2], a[3]);
    else if (menu && object == menu_popup && opcode == 1) { printf("waylandtest: menu dismissed\n"); close_menu(); }
    else if (menu && object == menu_xdg) { SEND(menu_xdg, 4, a[0]); show(menu, picture(65536, 120, 160, RED)); }
    else if (object == frame_cb && frame_cb && film[0]) { frame_cb = 0; shown++; }
    else if (object == frame_cb && frame_cb) {
        frame_cb = 0;
        if (++frames < 30) { frame_cb = next_id++; SEND(SURFACE, 3, frame_cb); SEND(SURFACE, 2, 0, 0, 1, 1); SEND(SURFACE, 6); }
        else printf("waylandtest: 30 frames\n");
    }
    (void)len;
}

/* Handle what arrives; 0 when the server hung up */
static int pump(void) {
    static union { char b[65536]; uint32_t w[16384]; } in;
    static int have, fds[64], nfds;
    char c[CMSG_SPACE(28 * 4)];
    struct iovec iov = { in.b + have, sizeof in - have };
    struct msghdr h = { .msg_iov = &iov, .msg_iovlen = 1, .msg_control = c, .msg_controllen = sizeof c };
    int n = recvmsg(sock, &h, MSG_CMSG_CLOEXEC);
    if (n <= 0) return 0;
    for (struct cmsghdr *cm = CMSG_FIRSTHDR(&h); cm; cm = CMSG_NXTHDR(&h, cm)) {
        int k = (cm->cmsg_len - CMSG_LEN(0)) / 4;
        memcpy(fds + nfds, CMSG_DATA(cm), 4 * k); nfds += k;
    }
    have += n;
    int at = 0;
    while (have - at >= 8) {
        uint32_t *m = in.w + at / 4; int len = m[1] >> 16;
        if (have - at < len) break;
        int takes = (m[0] == KEYBOARD && (m[1] & 0xFFFF) == 0) || (source && m[0] == source && (m[1] & 0xFFFF) == 1);
        if (takes && !nfds) die("a descriptor is missing");
        event(m[0], m[1] & 0xFFFF, m + 2, len - 8, fds);
        if (takes) { close(fds[0]); memmove(fds, fds + 1, 4 * --nfds); }
        at += len;
    }
    memmove(in.b, in.b + at, have - at); have -= at;
    return 1;
}

/* Send something wrong on a connection of its own; it must be answered with an error or a hang-up. */
static void bad(const char *what, const uint32_t *words, int n) {
    sock = dial();
    if (write(sock, words, n * 4) != n * 4) die("write");
    char buf[4096]; int r, error = 0;
    struct pollfd p = { sock, POLLIN, 0 };
    while (poll(&p, 1, 2000) > 0 && (r = read(sock, buf, sizeof buf)) > 0)
        for (int i = 0; i + 8 <= r; i += ((uint32_t *)(buf + i))[1] >> 16) if (!memcmp(buf + i, (uint32_t[]){ 1 }, 4) && !(buf[i + 4] | buf[i + 5])) error = 1;
    printf("waylandtest: %s: %s\n", what, error ? "refused" : "FAILED: not refused");
    close(sock);
}
#define BAD(what, ...) do { uint32_t w_[] = { __VA_ARGS__ }; bad(what, w_, sizeof w_ / 4); } while (0)
#define MSG(object, opcode, words) object, (8 + 4 * (words)) << 16 | (opcode)

static uint64_t now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1000000000ull + t.tv_nsec; }

#define SPAN 4000000000ull

/* System calls of another process for a while, and the longest that one took. */
static pid_t count_calls(const char *when) {
    pid_t p = fork();
    if (p) return p;
    uint64_t begin = now(), last = begin, t, longest = 0, calls = 0, late = 0;
    do {
        syscall(SYS_getppid);
        t = now(); calls++;
        if (t - last > longest) longest = t - last;
        if (t - last > 200000) late++;
        last = t;
    } while (t - begin < SPAN);
    printf("waylandtest: %s: %llu calls a second, longest %llu us, %llu above 200 us\n", when,
           (unsigned long long)(calls * 1000000000ull / (t - begin)), (unsigned long long)longest / 1000, (unsigned long long)late);
    _exit(0);
}

/* The window is there: show pictures in it. */
static void play(void) {
    int w = 0, h = 0, n = 0;
    pid_t other = count_calls("with a film");
    uint64_t begin = now();
    while (now() - begin < SPAN) {
        if (w != width || h != height) { /* the window got another size */
            int size = (w = width) * (h = height) * 4;
            if ((1 << 20) + 2 * size > POOL_SIZE) die("window too large");
            film[0] = picture(1 << 20, w, h, BLUE);
            film[1] = picture((1 << 20) + size, w, h, GREEN);
        }
        frame_cb = next_id++;
        SEND(SURFACE, 3, frame_cb);
        SEND(SURFACE, 1, film[n++ & 1], 0, 0);
        SEND(SURFACE, 2, 0, 0, width, height);
        SEND(SURFACE, 6);
        while (frame_cb) if (!pump()) die("hung up");
    }
    printf("waylandtest: film %dx%d: %llu pictures a second\n", width, height, (unsigned long long)(shown * 1000000000ull / (now() - begin)));
    waitpid(other, 0, 0);
    printf("waylandtest: film ends\n");
    exit(0);
}

/* OxideOS's own calls, without the Wayland server */
static long own(long n, long a, long b, long c, long d, long e) {
#ifdef __x86_64__
    register long r10 __asm__("r10") = d, r8 __asm__("r8") = e;
    __asm__ volatile("int $0x80" : "+a"(n) : "D"(a), "S"(b), "d"(c), "r"(r10), "r"(r8) : "memory", "cc", "rcx", "r11");
    return n;
#else
    register long x8 __asm__("x8") = n, x0 __asm__("x0") = a, x1 __asm__("x1") = b, x2 __asm__("x2") = c, x3 __asm__("x3") = d, x4 __asm__("x4") = e;
    __asm__ volatile("svc #1" : "+r"(x0) : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4) : "memory", "cc");
    return x0;
#endif
}
enum { CREATE = 425, PRESENT = 429, BLIT = 439, CONTROL = 441, FINE = 6 };
enum { WIDE = 1000, HIGH = 600, BYTES = WIDE * HIGH * 4 };

static uint32_t *fresh(uint32_t *at) {
    uint32_t *p = mmap(at, BYTES, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | (at ? MAP_FIXED : 0), -1, 0);
    if (p == MAP_FAILED) _exit(3);
    return p;
}

static void *take_away(void *at) { for (;;) { munmap(at, BYTES); fresh(at); usleep(300); } return 0; }

static void copy_for_ever(int with_thread, volatile int *copied) {
    uint32_t *p = fresh(0);
    pthread_t t;
    long w;
    /* The window of the one before may not be gone yet */
    for (int i = 0; (w = own(CREATE, (long)"Copies", 6, WIDE | (long)(HIGH + 34) << 32, 0, 0)) < 0; i++) { if (i == 500) _exit(2); usleep(10000); }
    own(CONTROL, w, FINE, 0, 0, 0);
    if (with_thread && pthread_create(&t, 0, take_away, p)) _exit(4);
    for (;;) { if (!own(BLIT, w, (long)p, WIDE, 0, WIDE | (long)HIGH << 32)) *copied = 1; own(PRESENT, w, 0, 0, 0, 0); }
}

static long free_kb(void) {
    char line[128]; long kb = 0;
    usleep(300000);
    FILE *f = fopen("/proc/meminfo", "r");
    if (!f) die("meminfo");
    while (fgets(line, sizeof line, f)) if (sscanf(line, "MemFree: %ld", &kb) == 1) break;
    fclose(f);
    return kb;
}

static int copies(void) {
    enum { ROUNDS = 200, FIRST = 20 }; /* the first ones fill what the kernel keeps for later */
    long before = 0;
    int wrong = 0, drew = 0;
    volatile int *copied = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (copied == MAP_FAILED) die("mmap");
    srand(7);
    for (int i = 0; i < ROUNDS + FIRST; i++) {
        if (i == FIRST) before = free_kb();
        *copied = 0;
        pid_t p = fork();
        if (!p) copy_for_ever(i & 1, copied);
        for (int n = 0; n < 1000 && !*copied; n++) usleep(1000);
        usleep(rand() % 15000);
        kill(p, SIGKILL);
        if (i >= FIRST) drew += *copied;
        int status;
        if (waitpid(p, &status, 0) != p || !WIFSIGNALED(status)) { printf("waylandtest: FAILED: round %d ended with %x\n", i, status); wrong++; }
    }
    long less = before - free_kb();
    for (int i = 0; i < 9 && less > 4096; i++) less = before - free_kb(); /* the desktop closes the last windows */
    printf("waylandtest: copies: %d rounds, %d drew, %d wrong, %ld KB less free\n", ROUNDS, drew, wrong, less);
    return wrong || drew < ROUNDS || less > 4096;
}

int main(int argc, char **argv) {
    setvbuf(stdout, 0, _IOLBF, 0);
    if (argc > 1 && !strcmp(argv[1], "copies")) return copies();
    int plays = argc > 1 && !strcmp(argv[1], "film");
    if (plays) { width = 1600; height = 900; waitpid(count_calls("alone"), 0, 0); }
    else if (argc > 1) {
        BAD("size too small", 1, 4 << 16);
        BAD("unknown object", MSG(77, 0, 0));
        BAD("unknown request", MSG(1, 9, 0));
        BAD("missing argument", MSG(1, 1, 0));
        BAD("id used twice", MSG(1, 1, 1), 1);
        BAD("server's id", MSG(1, 1, 1), 0xFF000001);
        BAD("string too long", MSG(1, 1, 1), 2, MSG(2, 0, 4), 1, 0xFFFFFFFF, 1, 3);
        BAD("unknown interface", MSG(1, 1, 1), 2, MSG(2, 0, 5), 1, 4, 0x006C7761, 1, 3);
        /* Go away in the middle of a message */
        sock = dial(); if (write(sock, "\1\0\0\0\0\0", 6) != 6) die("write"); close(sock);
        printf("waylandtest: bad requests done\n");
        return 0;
    }
    sock = dial();
    SEND(DISPLAY, 1, REGISTRY);
    SEND(DISPLAY, 0, SYNC);
    while (!done) if (!pump()) die("hung up");
    int fd = memfd_create("pool", MFD_CLOEXEC);
    if (fd < 0 || ftruncate(fd, POOL_SIZE)) die("memfd");
    pixels = mmap(0, POOL_SIZE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (pixels == MAP_FAILED) die("mmap");
    put(SHM, 0, (uint32_t[]){ POOL, POOL_SIZE }, 2, fd);
    SEND(DATA, 1, DEVICE, SEAT);
    SEND(SEAT, 0, POINTER); SEND(SEAT, 1, KEYBOARD);
    SEND(COMPOSITOR, 0, SURFACE); SEND(COMPOSITOR, 0, CHILD);
    SEND(SUBCOMPOSITOR, 1, SUB, CHILD, SURFACE);
    SEND(SUB, 1, 20, 20);
    show(CHILD, picture(0, 50, 50, GREEN));
    SEND(WM, 2, XDG, SURFACE);
    SEND(XDG, 1, TOP);
    put_string(TOP, 2, 0, 0, "Wayland test", 0, 0, -1);
    frame_cb = next_id++;
    SEND(SURFACE, 6);
    while (!drawn) if (!pump()) die("hung up");
    if (plays) play();
    SEND(SURFACE, 3, frame_cb); SEND(SURFACE, 6);
    printf("waylandtest: window shown\n");
    while (pump()) {}
    die("the server hung up");
}
