/* Tests of pseudo-terminals: line editing, signals, sessions, hanging up, and
 * the shell in one. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pty.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

static int failures;
#define CHECK(x) do { if (!(x)) { failures++; \
    printf("  line %d: %s (errno %d)\n", __LINE__, #x, errno); } } while (0)
#define RUN(x) do { printf("ptytest: %s\n", #x); fflush(stdout); x; } while (0)
#define FAILS(x, e) (errno = 0, (x) == -1 && errno == (e))

static int m, s; /* the ends of the terminal being tested */
static char seen[8192];

static int ready(int fd, int events, int ms)
{
    struct pollfd p = { fd, events, 0 };
    return poll(&p, 1, ms) == 1 ? p.revents : 0;
}

/* Wait until the terminal has shown `text`; what comes after it is kept for the
 * next time. */
static char left[8192];
static int shows(const char *text)
{
    size_t n = strlen(left);
    char *at;
    while (!(at = strstr(left, text))) {
        ssize_t got = ready(m, POLLIN, 5000) & POLLIN ? read(m, left + n, sizeof left - 1 - n) : 0;
        if (got <= 0) { printf("  no \"%s\" in \"%s\"\n", text, left); return 0; }
        left[n += got] = 0;
    }
    at += strlen(text);
    memmove(left, at, strlen(at) + 1);
    return 1;
}

static void type(const char *text) { CHECK(write(m, text, strlen(text)) == (ssize_t)strlen(text)); }

/* The next read of the slave returns this. */
static int gets_line(const char *text)
{
    char b[256];
    ssize_t n = ready(s, POLLIN, 1000) ? read(s, b, sizeof b) : -1;
    if (n == (ssize_t)strlen(text) && !memcmp(b, text, n)) return 1;
    printf("  read %zd bytes: \"%.*s\"\n", n, n > 0 ? (int)n : 0, b);
    return 0;
}

static void names(void)
{
    char name[64], path[64];
    struct stat a, b;
    int n = -1, fd, lock = 0;
    CHECK((m = open("/dev/ptmx", O_RDWR | O_NOCTTY)) >= 0);
    CHECK(ioctl(m, TIOCGPTN, &n) == 0 && n >= 0);
    snprintf(path, sizeof path, "/dev/pts/%d", n);
    CHECK(FAILS(open(path, O_RDWR | O_NOCTTY), EIO)); /* locked */
    CHECK(ioctl(m, TIOCSPTLCK, &lock) == 0);
    CHECK((s = open(path, O_RDWR | O_NOCTTY)) >= 0);
    CHECK(isatty(m) && isatty(s) && ttyname_r(s, name, sizeof name) == 0 && !strcmp(name, path));
    CHECK(stat(path, &a) == 0 && fstat(s, &b) == 0 && S_ISCHR(a.st_mode) && a.st_rdev == b.st_rdev && a.st_ino == b.st_ino);
    CHECK(chmod(path, 0600) == 0 && stat(path, &a) == 0 && (a.st_mode & 0777) == 0600);
    CHECK((fd = open("/dev/ptmx", O_RDWR | O_NOCTTY)) >= 0 && ioctl(fd, TIOCGPTN, &lock) == 0 && lock != n);
    close(fd);
    close(s);
    close(m);
    CHECK(FAILS(open(path, O_RDWR | O_NOCTTY), ENOENT));
}

static void editing(void)
{
    struct termios t;
    CHECK(openpty(&m, &s, NULL, NULL, NULL) == 0);
    CHECK(!ready(s, POLLIN, 0) && ready(s, POLLOUT, 0));
    type("hel");
    CHECK(!ready(s, POLLIN, 50)); /* not before Enter */
    type("lo\r");
    CHECK(shows("hello\r\n") && gets_line("hello\n"));
    type("abx\177c\r");
    CHECK(shows("abx\b \bc\r\n") && gets_line("abc\n"));
    type("one two\027six\r" "gone\025kept\r");
    CHECK(gets_line("one six\n") && gets_line("kept\n"));
    CHECK(shows("kept\r\n"));
    type("a\026\003b\r"); /* Ctrl+V: the next one is no command */
    CHECK(shows("a^Cb\r\n") && gets_line("a\003b\n"));
    type("part\004");
    CHECK(gets_line("part"));
    type("\004");
    CHECK(ready(s, POLLIN, 1000) && read(s, seen, 10) == 0); /* the end */
    type("long line\r");
    CHECK(read(s, seen, 4) == 4 && gets_line(" line\n"));
    CHECK(shows("long line\r\n"));
    CHECK(write(s, "x\ny", 3) == 3 && shows("x\r\ny"));
    type("\023");
    CHECK(!ready(s, POLLOUT, 0)); /* Ctrl+S */
    type("\021");
    CHECK(ready(s, POLLOUT, 0));

    CHECK(tcgetattr(s, &t) == 0);
    t.c_lflag &= ~ECHO;
    CHECK(tcsetattr(m, TCSANOW, &t) == 0); /* one terminal, either end */
    type("secret\r");
    CHECK(gets_line("secret\n") && !ready(m, POLLIN, 50));
}

static double since(struct timespec a)
{
    struct timespec b;
    clock_gettime(CLOCK_MONOTONIC, &b);
    return b.tv_sec - a.tv_sec + (b.tv_nsec - a.tv_nsec) / 1e9;
}

/* One write of more than the terminal holds ends when all of it is written. */
static void much(void)
{
    int size = 100000, at = 0, status = -1, wrong = 0;
    char *data = malloc(size);
    for (int i = 0; i < size; i++) data[i] = 'a' + i % 23;
    pid_t pid = fork();
    if (!pid) _exit(write(s, data, size) != size);
    while (at < size && ready(m, POLLIN, 5000) & POLLIN) {
        ssize_t n = read(m, seen, 1000);
        if (n <= 0) break;
        for (ssize_t i = 0; i < n; i++, at++) wrong += seen[i] != 'a' + at % 23;
    }
    CHECK(at == size && !wrong);
    CHECK(waitpid(pid, &status, 0) == pid && status == 0);
    free(data);
}

static void raw(void)
{
    struct termios t;
    struct timespec start;
    int n = 0;
    CHECK(tcgetattr(s, &t) == 0);
    cfmakeraw(&t);
    CHECK(tcsetattr(s, TCSAFLUSH, &t) == 0);
    type("a\r\003");
    CHECK(gets_line("a\r\003") && !ready(m, POLLIN, 0));
    CHECK(write(s, "\n", 1) == 1 && read(m, seen, 9) == 1 && seen[0] == '\n');
    t.c_cc[VMIN] = 3;
    CHECK(tcsetattr(s, TCSANOW, &t) == 0);
    type("ab");
    CHECK(!ready(s, POLLIN, 50) && ioctl(s, FIONREAD, &n) == 0 && n == 2);
    type("c");
    CHECK(gets_line("abc"));
    t.c_cc[VMIN] = 0;
    CHECK(tcsetattr(s, TCSANOW, &t) == 0 && read(s, seen, 9) == 0);
    t.c_cc[VTIME] = 3;
    CHECK(tcsetattr(s, TCSANOW, &t) == 0);
    clock_gettime(CLOCK_MONOTONIC, &start);
    CHECK(read(s, seen, 9) == 0);
    double took = since(start);
    CHECK(took > 0.2 && took < 2);

    /* More than fits: the writer waits, nothing is lost. */
    CHECK(fcntl(m, F_SETFL, O_NONBLOCK) == 0 && FAILS(read(m, seen, 1), EAGAIN));
    CHECK(fcntl(m, F_SETFL, 0) == 0);
    pid_t pid = fork();
    if (!pid) {
        for (int i = 0; i < 100000; i++) if (write(s, &(char){ i % 251 }, 1) != 1) _exit(1);
        _exit(0);
    }
    int total = 0, wrong = 0, status = -1;
    while (total < 100000 && ready(m, POLLIN, 5000)) {
        ssize_t got = read(m, seen, sizeof seen);
        for (int i = 0; i < got; i++) wrong += (unsigned char)seen[i] != total++ % 251;
    }
    CHECK(total == 100000 && !wrong && waitpid(pid, &status, 0) == pid && status == 0);
}

static void hanging_up(void)
{
    /* No slave left: the master sees the end, after what was written. */
    CHECK(write(s, "bye", 3) == 3 && close(s) == 0);
    CHECK(ready(m, POLLIN, 1000) & POLLHUP && read(m, seen, 9) == 3 && FAILS(read(m, seen, 9), EIO));
    close(m);
    /* No master left */
    CHECK(openpty(&m, &s, NULL, NULL, NULL) == 0);
    close(m);
    CHECK(ready(s, POLLIN, 1000) & POLLHUP && read(s, seen, 9) == 0 && FAILS(write(s, "x", 1), EIO));
    close(s);
}

static volatile sig_atomic_t resized;
static void on_resize(int sig) { resized = sig; }

/* The child is in a session of its own, with the terminal. */
static void sessions(void)
{
    struct winsize size = { 24, 80, 0, 0 };
    int status = -1;
    pid_t pid = forkpty(&m, NULL, NULL, &size);
    if (!pid) {
        struct winsize w;
        int fd = open("/dev/tty", O_RDWR), other_m, other_s, in[2];
        CHECK(getsid(0) == getpid() && getpgrp() == getpid());
        CHECK(fd >= 0 && tcgetpgrp(fd) == getpid() && tcgetsid(0) == getpid());
        CHECK(ioctl(0, TIOCGWINSZ, &w) == 0 && w.ws_row == 24 && w.ws_col == 80);
        CHECK(openpty(&other_m, &other_s, NULL, NULL, NULL) == 0);
        CHECK(FAILS(ioctl(other_s, TIOCSCTTY, 0), EPERM)); /* has one already */
        CHECK(FAILS(tcsetpgrp(0, 9999), EPERM));

        signal(SIGWINCH, on_resize);
        puts("resize");
        fflush(stdout);
        while (!resized) usleep(10000);
        CHECK(ioctl(0, TIOCGWINSZ, &w) == 0 && w.ws_col == 132);

        /* Ctrl+C is for the group in the foreground only. */
        CHECK(pipe(in) == 0);
        pid_t back = fork();
        if (!back) { setpgid(0, 0); for (;;) pause(); }
        setpgid(back, back);
        pid_t front = fork();
        if (!front) { setpgid(0, 0); (void)!write(in[1], "x", 1); for (;;) pause(); }
        setpgid(front, front);
        CHECK(read(in[0], &(char){0}, 1) == 1 && tcsetpgrp(0, front) == 0 && tcgetpgrp(0) == front);
        puts("interrupt");
        fflush(stdout);
        CHECK(waitpid(front, &status, 0) == front && WIFSIGNALED(status) && WTERMSIG(status) == SIGINT);
        CHECK(waitpid(back, &status, WNOHANG) == 0);
        CHECK(tcsetpgrp(0, getpid()) == 0);
        CHECK(kill(-back, SIGKILL) == 0 && waitpid(back, &status, 0) == back);

        /* Without a terminal there is no /dev/tty. */
        pid_t alone = fork();
        if (!alone) { setsid(); _exit(FAILS(open("/dev/tty", O_RDWR), ENXIO) ? 0 : 1); }
        CHECK(waitpid(alone, &status, 0) == alone && status == 0);
        puts(failures ? "child failed" : "child is fine");
        fflush(stdout);
        for (;;) pause(); /* until the terminal hangs up */
    }
    CHECK(pid > 0 && shows("resize"));
    size.ws_col = 132;
    CHECK(ioctl(m, TIOCSWINSZ, &size) == 0 && shows("interrupt"));
    type("\003");
    CHECK(shows("child is fine"));
    CHECK(close(m) == 0 && waitpid(pid, &status, 0) == pid);
    CHECK(WIFSIGNALED(status) && WTERMSIG(status) == SIGHUP);
}

/* Run `sh` with these arguments and input; what it prints is in `seen`. */
static int shell(const char *input, const char *option, const char *command)
{
    int in[2], out[2], status = -1;
    size_t n = 0;
    ssize_t got;
    CHECK(pipe(in) == 0 && pipe(out) == 0);
    pid_t pid = fork();
    if (!pid) {
        dup2(in[0], 0);
        dup2(out[1], 1);
        for (int i = 0; i < 2; i++) { close(in[i]); close(out[i]); }
        execl("/bin/sh", "sh", option, command, NULL);
        _exit(99);
    }
    close(in[0]);
    close(out[1]);
    CHECK(write(in[1], input, strlen(input)) == (ssize_t)strlen(input));
    close(in[1]);
    while ((got = read(out[0], seen + n, sizeof seen - 1 - n)) > 0) n += got;
    seen[n] = 0;
    close(out[0]);
    CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status));
    return WEXITSTATUS(status);
}

static void shell_commands(void)
{
    CHECK(shell("", "-c", "echo hi there") == 0 && !strcmp(seen, "hi there\n"));
    CHECK(shell("", "-c", "exit 3") == 3 && !strcmp(seen, ""));
    CHECK(shell("", "-c", "/bin/ptytest status 7") == 7);
    CHECK(shell("", "-c", "/bin/ptytest status 7\necho got $?") == 0 && !strcmp(seen, "got 7\n"));
    CHECK(shell("", "-c", "no-such-program") == 127);
    CHECK(shell("typed\n", "-c", "/bin/ptytest copy") == 0 && !strcmp(seen, "typed\n"));
    CHECK(shell("", "-c", "echo one two | wc -w") == 0 && strstr(seen, "2"));
    CHECK(shell("echo from a pipe\nexit 4\necho not this\n", NULL, NULL) == 4 && !strcmp(seen, "from a pipe\n"));
    CHECK(shell("echo no newline", NULL, NULL) == 0 && !strcmp(seen, "no newline\n"));
}

static void shell_in_terminal(void)
{
    int status = -1;
    left[0] = 0;
    pid_t pid = forkpty(&m, NULL, NULL, NULL);
    if (!pid) { execl("/bin/sh", "-sh", NULL); _exit(99); }
    CHECK(shows("$ "));
    type("ecX\177ho in-$?-terminal\r");
    CHECK(shows("\nin-0-terminal\r\n") && shows("$ "));
    type("sleep 60\r");
    CHECK(shows("sleep 60\r\n"));
    usleep(500000);
    type("\003");
    CHECK(shows("$ "));
    type("half a line\003");
    CHECK(shows("^C\r\n") && shows("$ "));
    type("ptytest copy\r");
    usleep(500000);
    type("to cat\r\004");
    CHECK(shows("to cat\r\nto cat\r\n") && shows("$ "));
    /* Ctrl+Z, and a program in the background that wants to read */
    type("ptytest copy\r");
    usleep(500000);
    type("\032");
    CHECK(shows("Stopped  ptytest copy") && shows("$ "));
    type("echo still $?\r");
    CHECK(shows("still 148\r\n") && shows("$ "));
    type("fg\r");
    usleep(300000);
    type("goes on\r\004");
    CHECK(shows("goes on\r\ngoes on\r\n") && shows("$ "));
    type("ptytest copy &\r");
    CHECK(shows("[1] ") && shows("$ "));
    usleep(300000);
    type("jobs\r");
    CHECK(shows("Stopped  ptytest copy") && shows("$ "));
    type("fg\r");
    usleep(300000);
    type("\003");
    CHECK(shows("$ "));
    type("sleep 6 | ptytest copy\r");
    usleep(500000);
    type("\032");
    CHECK(shows("Stopped  sleep 6 | ptytest copy") && shows("$ "));
    type("bg\r");
    CHECK(shows("Running") && shows("$ "));
    type("exit 5\r");
    CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 5);
    close(m);
    left[0] = 0;
    pid = forkpty(&m, NULL, NULL, NULL);
    if (!pid) { execl("/bin/sh", "-sh", NULL); _exit(99); }
    CHECK(shows("$ "));
    type("\004");
    CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    close(m);
}

int main(int argc, char **argv)
{
    if (argc == 3 && !strcmp(argv[1], "status")) return atoi(argv[2]);
    if (argc == 2 && !strcmp(argv[1], "copy")) { /* stdin to stdout */
        ssize_t n;
        while ((n = read(0, seen, sizeof seen)) > 0) (void)!write(1, seen, n);
        return n != 0;
    }
    RUN(names());
    RUN(editing());
    RUN(raw());
    RUN(much());
    RUN(hanging_up());
    RUN(sessions());
    RUN(shell_commands());
    RUN(shell_in_terminal());
    puts(failures ? "ptytest: FAILED" : "ptytest: ALL OK");
    return failures != 0;
}
