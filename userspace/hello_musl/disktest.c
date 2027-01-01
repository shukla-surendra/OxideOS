/* Tests of the disk's file system: links, directories, times, big files and
 * the calls that start from an open directory. Needs an ext2 root.
 *
 *   disktest          run everything, and leave some files behind
 *   disktest check    after a restart: are they still as they were?
 *   disktest crash N  write and delete files N times, storing each; tools/test-journal.py
 *                     looks at what is left of them if the power fails meanwhile
 *   disktest tty      the terminal, without a disk; somebody has to type a key */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <pwd.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/file.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <stdint.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/socket.h>
#include <sys/statvfs.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int failures;
#define CHECK(x) do { if (!(x)) { failures++; \
    printf("  line %d: %s (errno %d)\n", __LINE__, #x, errno); } } while (0)
#define FAILS(x, e) do { errno = 0; CHECK((x) == -1 && errno == (e)); } while (0)
#define RUN(x) do { printf("disktest: %s\n", #x); x; } while (0)

static char block[65536];

static int put(const char *path, const char *text)
{
    int f = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    ssize_t n = write(f, text, strlen(text));
    close(f);
    return n == (ssize_t)strlen(text);
}

static int holds(const char *path, const char *text)
{
    char got[256];
    int f = open(path, O_RDONLY);
    ssize_t n = read(f, got, sizeof got);
    close(f);
    return n == (ssize_t)strlen(text) && memcmp(got, text, n) == 0;
}

static void links(void)
{
    char buf[256], longer[200];
    struct stat a, b;
    CHECK(put("real", "hello"));
    CHECK(symlink("real", "soft") == 0 && holds("soft", "hello"));
    CHECK(readlink("soft", buf, sizeof buf) == 4 && memcmp(buf, "real", 4) == 0);
    CHECK(readlink("soft", buf, 2) == 2);
    FAILS(readlink("real", buf, sizeof buf), EINVAL);
    FAILS(readlink("none", buf, sizeof buf), ENOENT);
    CHECK(lstat("soft", &a) == 0 && S_ISLNK(a.st_mode) && a.st_size == 4);
    CHECK(stat("soft", &a) == 0 && S_ISREG(a.st_mode) && stat("real", &b) == 0 && a.st_ino == b.st_ino);
    FAILS(symlink("x", "soft"), EEXIST);
    FAILS(open("soft", O_RDONLY | O_NOFOLLOW), ELOOP);
    /* writing goes through the link, also to a file that isn't there yet */
    CHECK(put("soft", "changed") && holds("real", "changed"));
    CHECK(symlink("later", "dangling") == 0);
    FAILS(open("dangling", O_RDONLY), ENOENT);
    FAILS(open("dangling", O_WRONLY | O_CREAT | O_EXCL, 0644), EEXIST);
    CHECK(put("dangling", "new") && holds("later", "new"));

    /* directories, and `..` behind a link */
    CHECK(mkdir("d", 0755) == 0 && mkdir("d/sub", 0755) == 0 && put("d/sub/f", "deep") && put("d/up", "up"));
    CHECK(symlink("d/sub", "dir") == 0 && holds("dir/f", "deep") && holds("dir/../up", "up"));
    CHECK(symlink("/d2/sub", "abs") == 0);
    FAILS(rmdir("dir"), ENOTDIR);
    CHECK(lstat("dir", &a) == 0 && S_ISLNK(a.st_mode) && lstat("dir/", &a) == 0 && S_ISDIR(a.st_mode));
    CHECK(chdir("dir") == 0 && getcwd(buf, sizeof buf) && strstr(buf, "/d/sub") && chdir("../..") == 0);
    CHECK(symlink("/tmp", "tmp") == 0 && put("tmp/disktest.x", "ram") && holds("/tmp/disktest.x", "ram"));
    unlink("/tmp/disktest.x");

    /* loops, chains and long targets */
    CHECK(symlink("two", "one") == 0 && symlink("one", "two") == 0);
    FAILS(open("one", O_RDONLY), ELOOP);
    CHECK(symlink("soft", "chain") == 0 && holds("chain", "changed"));
    memset(longer, 'n', sizeof longer);
    longer[150] = 0;
    CHECK(put(longer, "long") && symlink(longer, "longlink") == 0 && holds("longlink", "long"));
    CHECK(readlink("longlink", buf, sizeof buf) == 150 && memcmp(buf, longer, 150) == 0);

    /* removing and renaming mean the link, not what it leads to */
    CHECK(unlink("soft") == 0 && holds("real", "changed"));
    CHECK(rename("longlink", "moved") == 0 && lstat("moved", &a) == 0 && S_ISLNK(a.st_mode));

    /* several names for one file */
    CHECK(link("real", "hard") == 0 && stat("hard", &a) == 0 && a.st_nlink == 2);
    CHECK(put("hard", "both") && holds("real", "both") && unlink("real") == 0 && holds("hard", "both"));
    CHECK(stat("hard", &a) == 0 && a.st_nlink == 1);
    FAILS(link("d", "d3"), EPERM);
    FAILS(link("hard", "/dev/shm/hard"), EXDEV);
}

static int by_name(const void *a, const void *b) { return strcmp(*(char *const *)a, *(char *const *)b); }

static void directories(void)
{
    enum { N = 700 };
    char name[64], *seen[N + 10];
    int n = 0, types = 1;
    CHECK(mkdir("many", 0755) == 0);
    FAILS(mkdir("many", 0755), EEXIST);
    for (int i = 0; i < N; i++) {
        sprintf(name, "many/library-number-%04d.so", i);
        CHECK(i % 7 ? put(name, "x") : symlink("elsewhere", name) == 0);
    }
    DIR *d = opendir("many");
    CHECK(d != NULL);
    for (struct dirent *e; d && (e = readdir(d));) {
        if (e->d_name[0] == '.' || n >= N + 10) continue;
        types &= e->d_type == (atoi(e->d_name + 15) % 7 ? DT_REG : DT_LNK);
        seen[n++] = strdup(e->d_name);
    }
    CHECK(n == N && types);
    qsort(seen, n, sizeof *seen, by_name);
    for (int i = 0; i < n; i++) {
        sprintf(name, "library-number-%04d.so", i);
        CHECK(strcmp(seen[i], name) == 0);
        free(seen[i]);
    }
    /* Going through a list while deleting what is in it. */
    rewinddir(d);
    n = 0;
    for (struct dirent *e; d && (e = readdir(d));)
        if (e->d_name[0] != '.') n += unlinkat(dirfd(d), e->d_name, 0) == 0;
    closedir(d);
    CHECK(n == N && rmdir("many") == 0);

    CHECK(mkdir("full", 0755) == 0 && put("full/x", "x") && mkdir("empty", 0755) == 0);
    FAILS(rmdir("full"), ENOTEMPTY);
    FAILS(unlink("empty"), EISDIR);
    FAILS(rename("empty", "full"), ENOTEMPTY);
    CHECK(rename("full", "empty") == 0 && holds("empty/x", "x"));
    FAILS(rename("empty", "empty/inside"), EINVAL);
    FAILS(open("empty/x/y", O_RDONLY), ENOENT); /* ENOTDIR on Linux */
}

static void relative(void)
{
    struct stat a;
    char buf[64];
    int d = open("d", O_RDONLY | O_DIRECTORY);
    CHECK(d >= 0);
    FAILS(open("hard", O_RDONLY | O_DIRECTORY), ENOTDIR);
    FAILS(open("d", O_WRONLY), EISDIR);
    CHECK(mkdirat(d, "at", 0700) == 0 && fstatat(d, "at", &a, 0) == 0 && (a.st_mode & 0777) == 0700);
    int f = openat(d, "at/file", O_WRONLY | O_CREAT | O_EXCL, 0755);
    CHECK(f >= 0 && write(f, "at", 2) == 2);
    CHECK(fchmod(f, 0640) == 0 && fstat(f, &a) == 0 && (a.st_mode & 0777) == 0640);
    CHECK(fstatat(f, "", &a, AT_EMPTY_PATH) == 0 && a.st_size == 2);
    struct timespec t[2] = { { 1000000000, 0 }, { 1234567890, 0 } };
    CHECK(futimens(f, t) == 0);

    /* A directory's time tells that names in it came or went. */
    struct stat dir;
    CHECK(utimensat(AT_FDCWD, "d/at", t, 0) == 0 && stat("d/at", &dir) == 0 && dir.st_mtime == 1234567890);
    CHECK(mkdir("d/at/new", 0755) == 0 && stat("d/at", &dir) == 0 && dir.st_mtime > 1234567890);
    CHECK(utimensat(AT_FDCWD, "d/at", t, 0) == 0 && rmdir("d/at/new") == 0);
    CHECK(stat("d/at", &dir) == 0 && dir.st_mtime > 1234567890);
    close(f);
    CHECK(holds("d/at/file", "at") && stat("d/at/file", &a) == 0 && a.st_mtime == 1234567890 && a.st_atime == 1000000000);
    CHECK(symlinkat("file", d, "at/link") == 0 && readlinkat(d, "at/link", buf, sizeof buf) == 4);
    CHECK(linkat(d, "at/file", AT_FDCWD, "linked", 0) == 0 && holds("linked", "at"));
    CHECK(renameat(d, "at/file", AT_FDCWD, "from-at") == 0 && holds("from-at", "at"));
    CHECK(faccessat(d, "sub/f", R_OK, 0) == 0);
    FAILS(faccessat(d, "sub/f", X_OK, 0), EACCES);
    CHECK(unlinkat(d, "at/link", 0) == 0 && unlinkat(d, "at", AT_REMOVEDIR) == 0);
    CHECK(fchdir(d) == 0 && holds("up", "up") && chdir("..") == 0);
    close(d);
    FAILS(openat(d, "up", O_RDONLY), EBADF);
}

/* Past the blocks that the inode knows itself, with a hole. */
static int mode_of(const char *path)
{
    struct stat a;
    return stat(path, &a) == 0 ? (int)(a.st_mode & 0777) : -1;
}

/* Who may read a new file. ssh-keygen hides private keys by umask alone. */
static void new_files(void)
{
    int status;
    mode_t before = umask(077);
    CHECK(put("secret", "x") && mode_of("secret") == 0600);
    CHECK(mkdir("private", 0755) == 0 && mode_of("private") == 0700);
    pid_t child = fork(); /* has the mask of its parent, and then its own */
    if (child == 0) _exit(umask(0) != 077);
    CHECK(waitpid(child, &status, 0) == child && status == 0);
    CHECK(umask(before) == 077);
    CHECK(put("public", "x") && mode_of("public") == (0644 & ~(int)before));
    int f = creat("created", 0600);
    CHECK(f >= 0 && close(f) == 0 && mode_of("created") == 0600);
    CHECK(unlink("secret") == 0 && rmdir("private") == 0 && unlink("public") == 0 && unlink("created") == 0);
}

static void user(void)
{
    struct passwd *p = getpwuid(getuid());
    CHECK(p && strcmp(p->pw_name, "oxide") == 0 && strcmp(p->pw_dir, getenv("HOME")) == 0);
    struct group *g = getgrgid(getgid());
    CHECK(g && strcmp(g->gr_name, "oxide") == 0);
}

static int as(uid_t uid, gid_t gid, int (*what)(void))
{
    int status;
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
        gid_t more[1] = { 3000 };
        CHECK(setgroups(1, more) == 0 && setgid(gid) == 0 && setuid(uid) == 0);
        what();
        fflush(stdout);
        _exit(failures != 0);
    }
    return waitpid(child, &status, 0) == child && status == 0;
}

static int stranger(void)
{
    struct stat a;
    struct sockaddr_un to = { .sun_family = AF_UNIX, .sun_path = "sock" };
    char *args[] = { "locked-program", 0 };
    gid_t more[4];
    CHECK(getuid() == 2000 && geteuid() == 2000 && getgid() == 2001 && getgroups(4, more) == 1 && more[0] == 3000);
    FAILS(setuid(1000), EPERM);
    FAILS(setuid(0), EPERM);
    FAILS(setgid(1000), EPERM);
    FAILS(setgroups(0, 0), EPERM);
    /* reading and writing: as anybody, as one of the group, or not at all */
    CHECK(holds("open", "x"));
    FAILS(open("open", O_WRONLY), EACCES);
    FAILS(open("open", O_RDONLY | O_TRUNC), EACCES);
    FAILS(truncate("open", 0), EACCES);
    FAILS(open("closed", O_RDONLY), EACCES);
    CHECK(holds("group", "x") && holds("group2", "x"));
    FAILS(open("group", O_WRONLY), EACCES);
    FAILS(open("not-for-group", O_RDONLY), EACCES);
    CHECK(access("open", R_OK) == 0 && access("closed", F_OK) == 0);
    FAILS(access("open", W_OK), EACCES);
    FAILS(access("closed", R_OK), EACCES);
    /* directories: in them, through them, what is in them */
    FAILS(open("dark/file", O_RDONLY), EACCES);
    FAILS(stat("dark/file", &a), EACCES);
    FAILS(stat("dark/../open", &a), EACCES);
    FAILS(open("way", O_RDONLY), EACCES);
    FAILS(chdir("dark"), EACCES);
    CHECK(opendir("dark") == NULL && errno == EACCES);
    CHECK(holds("passage/file", "x") && opendir("passage") == NULL && errno == EACCES);
    /* only who may write to a directory changes what is in it */
    FAILS(open("new", O_WRONLY | O_CREAT, 0644), EACCES);
    FAILS(mkdir("new", 0755), EACCES);
    FAILS(mkdir("dark", 0755), EEXIST);
    FAILS(symlink("x", "new"), EACCES);
    FAILS(link("open", "all/new"), EPERM);
    FAILS(unlink("open"), EACCES);
    FAILS(unlink("nothing"), ENOENT);
    FAILS(rmdir("dark"), EACCES);
    FAILS(rename("open", "all/open"), EACCES);
    CHECK(put("all/mine", "y") && stat("all/mine", &a) == 0 && a.st_uid == 2000 && a.st_gid == 2001);
    CHECK(mkdir("all/dir", 0755) == 0 && stat("all/dir", &a) == 0 && a.st_uid == 2000);
    CHECK(symlink("mine", "all/link") == 0 && lstat("all/link", &a) == 0 && a.st_uid == 2000);
    CHECK(put("family/file", "y") && stat("family/file", &a) == 0 && a.st_gid == 3000);
    FAILS(unlink("all/theirs"), EPERM);
    FAILS(rename("all/theirs", "all/x"), EPERM);
    FAILS(rename("all/mine", "all/theirs"), EPERM);
    /* mode, owner and times are for the owner */
    FAILS(chmod("open", 0777), EPERM);
    FAILS(chown("open", 2000, -1), EPERM);
    FAILS(utimensat(AT_FDCWD, "open", 0, 0), EACCES);
    FAILS(utimensat(AT_FDCWD, "open", (struct timespec[2]){ { 1, 0 }, { 1, 0 } }, 0), EPERM);
    int f = open("open", O_RDONLY);
    FAILS(fchmod(f, 0777), EPERM);
    FAILS(fchown(f, 2000, -1), EPERM);
    close(f);
    CHECK(chmod("all/mine", 0600) == 0 && chown("all/mine", -1, 3000) == 0);
    FAILS(chown("all/mine", 1000, -1), EPERM);
    FAILS(chown("all/mine", -1, 1000), EPERM);
    CHECK(rename("all/mine", "all/moved") == 0 && unlink("all/moved") == 0 && unlink("all/link") == 0 && rmdir("all/dir") == 0);
    /* in /tmp, and files in memory */
    FAILS(open("/tmp/disktest.closed", O_RDONLY), EACCES);
    FAILS(unlink("/tmp/disktest.closed"), EPERM);
    CHECK(put("/tmp/disktest.mine", "y") && stat("/tmp/disktest.mine", &a) == 0 && a.st_uid == 2000);
    CHECK(chmod("/tmp/disktest.mine", 0600) == 0 && unlink("/tmp/disktest.mine") == 0);
    FAILS(shm_open("/disktest", O_RDONLY, 0), EACCES);
    /* programs and sockets */
    FAILS(execv("./locked-program", args), EACCES);
    FAILS(connect(socket(AF_UNIX, SOCK_STREAM, 0), (void *)&to, sizeof to), EACCES);
    /* and none of the machine's own calls, which know no users */
    FAILS(syscall(1721, "native", 6), ENOSYS);
    return 0;
}

/* The user that started the program, and the one that it is for a while. */
static int in_turns(void)
{
    uid_t r, e, s;
    CHECK(seteuid(2000) == 0 && getuid() == 1000 && geteuid() == 2000);
    FAILS(open("closed", O_RDONLY), EACCES);
    CHECK(access("closed", R_OK) == 0);
    CHECK(seteuid(1000) == 0 && holds("closed", "x"));
    CHECK(setresuid(2000, 2000, 1000) == 0 && getresuid(&r, &e, &s) == 0 && r == 2000 && e == 2000 && s == 1000);
    CHECK(setuid(1000) == 0 && geteuid() == 1000 && setuid(2000) == 0);
    FAILS(setuid(1000), EPERM);
    return 0;
}

/* Files are kept from other users; the owner of the machine may do everything. */
static void permissions(void)
{
    struct sockaddr_un at = { .sun_family = AF_UNIX, .sun_path = "sock" };
    struct stat a;
    CHECK(mkdir("perm", 0755) == 0 && chdir("perm") == 0);
    CHECK(put("open", "x") && put("closed", "x") && put("group", "x") && put("group2", "x") && put("not-for-group", "x"));
    CHECK(chmod("closed", 0600) == 0 && chmod("group", 0640) == 0 && chmod("group2", 0640) == 0 && chmod("not-for-group", 0604) == 0);
    CHECK(chown("group", -1, 2001) == 0 && chown("group2", -1, 3000) == 0 && chown("not-for-group", -1, 2001) == 0);
    CHECK(mkdir("dark", 0700) == 0 && put("dark/file", "x") && symlink("dark/file", "way") == 0);
    CHECK(mkdir("passage", 0711) == 0 && put("passage/file", "x"));
    CHECK(mkdir("all", 0755) == 0 && chmod("all", 01777) == 0 && put("all/theirs", "x"));
    CHECK(mkdir("family", 0755) == 0 && chown("family", -1, 3000) == 0 && chmod("family", 02775) == 0);
    CHECK(put("locked-program", "#!/bin/disktest show\n") && chmod("locked-program", 0744) == 0);
    CHECK(put("/tmp/disktest.closed", "x") && chmod("/tmp/disktest.closed", 0600) == 0);
    int m = shm_open("/disktest", O_RDWR | O_CREAT, 0600), s = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(m >= 0 && close(m) == 0 && bind(s, (void *)&at, sizeof at) == 0 && listen(s, 1) == 0);
    CHECK(chmod("sock", 0700) == 0);
    CHECK(as(2000, 2001, stranger));
    CHECK(as(1000, 1000, in_turns));
    CHECK(chown("open", 100000, 70000) == 0 && stat("open", &a) == 0 && a.st_uid == 100000 && a.st_gid == 70000);
    CHECK(holds("family/file", "y") && put("family/file", "z"));
    close(s);
    CHECK(shm_unlink("/disktest") == 0 && unlink("/tmp/disktest.closed") == 0 && chdir("..") == 0);
}

/* A program in a file that ends with what this call returns, such as getuid. */
static int asks(const char *path, int call)
{
#ifdef __aarch64__
    enum { MACHINE = 183 };
    uint32_t code[] = { 0xD2800008 | call << 5, 0xD4000001, 0xD2800008 | SYS_exit << 5, 0xD4000001 };
#else
    enum { MACHINE = 62 };
    unsigned char code[] = { 0xB8, call, 0, 0, 0, 0x0F, 5, 0x89, 0xC7, 0xB8, SYS_exit, 0, 0, 0, 0x0F, 5 };
#endif
    enum { AT = 0x400000, HEAD = 64 + 56 };
    struct { unsigned char id[16]; uint16_t type, machine; uint32_t version; uint64_t entry, segments, sections;
        uint32_t flags; uint16_t size, each, count, rest[3];
        uint32_t load, rights; uint64_t offset, at, physical, in_file, in_memory, align; } head = {
        { 0x7F, 'E', 'L', 'F', 2, 1, 1 }, 2, MACHINE, 1, AT + HEAD, 64, 0, 0, 64, 56, 1, { 0 },
        1, 5, 0, AT, AT, HEAD + sizeof code, HEAD + sizeof code, 4096 };
    _Static_assert(sizeof head == HEAD, "the head of a program");
    int f = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0755);
    int good = write(f, &head, HEAD) == HEAD && write(f, code, sizeof code) == sizeof code;
    return close(f) == 0 && good;
}

static int answer(const char *path)
{
    int status;
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) { execl(path, path, (char *)0); _exit(255); }
    return waitpid(child, &status, 0) == child && WIFEXITED(status) ? WEXITSTATUS(status) : -1;
}

static int all_bits(const char *path)
{
    struct stat a;
    return stat(path, &a) == 0 ? (int)(a.st_mode & 07777) : -1;
}

static int starts_them(void)
{
    enum { ME = 2000 & 255, MY_GROUP = 2001 & 255 };
    CHECK(answer("./plain") == ME);
    CHECK(answer("./euid") == 77 && answer("./uid") == ME);
    CHECK(answer("./egid") == 78 && answer("./gid") == MY_GROUP);
    CHECK(answer("./not-egid") == MY_GROUP); /* the group may not run it */
    /* what it starts has only what it has itself */
    CHECK(geteuid() == 2000);
    FAILS(setuid(77), EPERM);
    /* whoever changes the program takes that away */
    int f = open("writable", O_WRONLY);
    CHECK(f >= 0 && close(f) == 0 && all_bits("writable") == 0777);
    CHECK(chmod("mine", 06755) == 0 && all_bits("mine") == 04755); /* not in that group */
    CHECK(prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) == 0);
    FAILS(prctl(PR_SET_NO_NEW_PRIVS, 0, 0, 0, 0), EINVAL);
    CHECK(prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0 && prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) == 1);
    CHECK(answer("./euid") == ME && answer("./egid") == MY_GROUP);
    return 0;
}

/* Programs that run as their owner, whoever starts them. */
static void setuid_programs(void)
{
    CHECK(mkdir("setuid", 0755) == 0 && chdir("setuid") == 0);
    CHECK(asks("plain", SYS_geteuid) && asks("euid", SYS_geteuid) && asks("uid", SYS_getuid));
    CHECK(asks("egid", SYS_getegid) && asks("gid", SYS_getgid) && asks("not-egid", SYS_getegid));
    CHECK(put("writable", "x") && put("mine", "x"));
    const char *all[] = { "plain", "euid", "uid", "egid", "gid", "not-egid", "writable" };
    for (int i = 0; i < 7; i++) CHECK(chown(all[i], 77, 78) == 0);
    CHECK(chown("mine", 2000, 78) == 0);
    CHECK(chmod("euid", 04755) == 0 && chmod("uid", 04755) == 0 && chmod("egid", 02755) == 0 && chmod("gid", 02755) == 0);
    CHECK(chmod("not-egid", 02745) == 0 && chmod("writable", 06777) == 0);
    CHECK(as(2000, 2001, starts_them));
    /* another owner: no longer */
    CHECK(all_bits("euid") == 04755 && chown("euid", 79, -1) == 0 && all_bits("euid") == 0755);
    int f = open("egid", O_RDONLY);
    CHECK(fchown(f, 79, 79) == 0 && all_bits("egid") == 0755 && close(f) == 0);
    CHECK(chdir("..") == 0);
}

static void big_files(void)
{
    enum { MB = 24 };
    struct stat a;
    struct timespec from, to;
    clock_gettime(CLOCK_MONOTONIC, &from);
    int f = open("big", O_RDWR | O_CREAT | O_TRUNC, 0644);
    for (int i = 0; i < MB * 16; i++) {
        memset(block, i * 31 + 1, sizeof block);
        CHECK(write(f, block, sizeof block) == sizeof block);
    }
    CHECK(fsync(f) == 0);
    int good = lseek(f, 0, SEEK_SET) == 0;
    for (int i = 0; i < MB * 16; i++) {
        /* in odd pieces */
        good &= read(f, block, 5000) == 5000 && read(f, block + 5000, sizeof block - 5000) == sizeof block - 5000;
        good &= block[0] == (char)(i * 31 + 1) && !memcmp(block, block + 1, sizeof block - 1);
    }
    CHECK(good && read(f, block, 1) == 0);
    clock_gettime(CLOCK_MONOTONIC, &to);
    printf("  %d MB written and read in %ld ms\n", MB, (to.tv_sec - from.tv_sec) * 1000 + (to.tv_nsec - from.tv_nsec) / 1000000);
    CHECK(pwrite(f, "end", 3, 100L << 20) == 3 && fstat(f, &a) == 0 && a.st_size == (100L << 20) + 3);
    CHECK(a.st_blocks * 512 < 30L << 20);
    CHECK(pread(f, block, 8, 50L << 20) == 8 && !block[0] && !block[7]);
    CHECK(ftruncate(f, 5L << 20) == 0 && pread(f, block, 1, 5L << 20) == 0);
    CHECK(pread(f, block, 1, (5L << 20) - 1) == 1 && block[0] == (char)(79 * 31 + 1));
    close(f);
}

/* A file in /tmp, which is in memory, that loses its name while it is open: it can still
   be used, made larger and shared. The pictures of programs go to the desktop like this. */
static void nameless(void)
{
    char buf[8] = "", name[] = "/tmp/disktest.XXXXXX";
    struct stat a;
    int f = mkstemp(name), other;
    CHECK(f >= 0 && write(f, "before", 6) == 6 && unlink(name) == 0 && stat(name, &a) == -1 && errno == ENOENT);
    CHECK(write(f, "+", 1) == 1 && pread(f, buf, 7, 0) == 7 && !strcmp(buf, "before+"));
    CHECK(ftruncate(f, 100000) == 0 && fstat(f, &a) == 0 && a.st_size == 100000);
    char *m = mmap(NULL, 100000, PROT_READ | PROT_WRITE, MAP_SHARED, f, 0);
    CHECK(m != MAP_FAILED);
    if (m != MAP_FAILED) {
        m[99999] = 'z';
        CHECK(!memcmp(m, "before+", 7) && pread(f, buf, 1, 99999) == 1 && buf[0] == 'z');
        munmap(m, 100000);
    }
    close(f);
    /* the same when another takes its name; and those after it stay what they are */
    CHECK(put("/tmp/disktest.a", "old") && put("/tmp/disktest.b", "new") && put("/tmp/disktest.c", "third"));
    f = open("/tmp/disktest.a", O_RDONLY);
    other = open("/tmp/disktest.c", O_RDONLY);
    CHECK(rename("/tmp/disktest.b", "/tmp/disktest.a") == 0 && holds("/tmp/disktest.a", "new"));
    memset(buf, 0, sizeof buf);
    CHECK(read(f, buf, 7) == 3 && !strcmp(buf, "old") && read(other, buf, 7) == 5 && !memcmp(buf, "third", 5));
    close(f);
    close(other);
    unlink("/tmp/disktest.a");
    unlink("/tmp/disktest.c");
}

/* fcntl about the bytes from start; no length is up to the end. */
static int record(int f, int command, int type, off_t start, off_t len)
{
    struct flock l = { .l_type = type, .l_whence = SEEK_SET, .l_start = start, .l_len = len };
    return fcntl(f, command, &l);
}

/* What another process sees in the way of a lock for writing: "start+len type", or "free". */
static const char *in_the_way(const char *path, off_t start, off_t len, pid_t holder)
{
    static char *seen;
    int status;
    if (!seen) seen = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    pid_t child = fork();
    if (child == 0) {
        struct flock l = { .l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = start, .l_len = len };
        int f = open(path, O_RDWR);
        if (fcntl(f, F_GETLK, &l)) sprintf(seen, "errno %d", errno);
        else if (l.l_type == F_UNLCK) strcpy(seen, "free");
        else if (l.l_pid != holder) sprintf(seen, "held by %d", l.l_pid);
        else sprintf(seen, "%ld+%ld %c", (long)l.l_start, (long)l.l_len, l.l_type == F_WRLCK ? 'w' : 'r');
        _exit(0);
    }
    waitpid(child, &status, 0);
    return seen;
}
#define SEES(start, len, what) do { const char *s_ = in_the_way(path, start, len, holder); \
    if (strcmp(s_, what)) { failures++; printf("  line %d: %s from %d+%d: %s, not %s\n", __LINE__, path, start, len, s_, what); } } while (0)

/* Ends well if the child does within some seconds. */
static int ends_well(pid_t child)
{
    int status;
    for (int i = 0; i < 500; i++) {
        if (waitpid(child, &status, WNOHANG) == child) return WIFEXITED(status) && WEXITSTATUS(status) == 0;
        usleep(10000);
    }
    kill(child, SIGKILL);
    waitpid(child, &status, 0);
    return 0;
}

/* Has the other process come to where it waits? It wrote a byte just before. */
static void until_it_waits(int from)
{
    char c;
    CHECK(read(from, &c, 1) == 1);
    usleep(100000);
}

static void nothing(int s) { (void)s; }

static void locks(const char *path)
{
    pid_t holder = getpid(), child, other;
    int p[2], f, g;
    CHECK(put(path, "0123456789"));
    f = open(path, O_RDWR);
    CHECK(pipe(p) == 0);

    /* parts of a file: split, joined, and changed between reading and writing */
    SEES(0, 0, "free");
    CHECK(record(f, F_SETLK, F_WRLCK, 10, 90) == 0);
    SEES(0, 0, "10+90 w");
    SEES(0, 10, "free");
    SEES(100, 0, "free");
    CHECK(record(f, F_SETLK, F_UNLCK, 40, 20) == 0);
    SEES(0, 0, "10+30 w");
    SEES(40, 20, "free");
    SEES(40, 0, "60+40 w");
    CHECK(record(f, F_SETLK, F_RDLCK, 20, 10) == 0);
    SEES(20, 5, "20+10 r");
    SEES(30, 5, "30+10 w");
    CHECK(record(f, F_SETLK, F_WRLCK, 20, 10) == 0 && record(f, F_SETLK, F_WRLCK, 40, 20) == 0);
    SEES(0, 0, "10+90 w");
    CHECK(record(f, F_SETLK, F_WRLCK, 100, 0) == 0);
    SEES(200, 1, "10+0 w");
    CHECK(record(f, F_SETLK, F_UNLCK, 0, 0) == 0);
    SEES(0, 0, "free");

    /* from the position, from the end, and backwards */
    struct flock l = { .l_type = F_WRLCK, .l_whence = SEEK_END, .l_start = -2, .l_len = -3 };
    CHECK(fcntl(f, F_SETLK, &l) == 0);
    SEES(0, 0, "5+3 w");
    l = (struct flock){ .l_type = F_UNLCK, .l_whence = SEEK_CUR, .l_start = 1, .l_len = 1 };
    CHECK(lseek(f, 5, SEEK_SET) == 5 && fcntl(f, F_SETLK, &l) == 0);
    SEES(6, 0, "7+1 w");
    l = (struct flock){ .l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = 1, .l_len = -2 };
    FAILS(fcntl(f, F_SETLK, &l), EINVAL);
    FAILS(record(f, F_SETLK, 9, 0, 0), EINVAL);
    FAILS(record(999, F_SETLK, F_WRLCK, 0, 0), EBADF);
    g = open(path, O_RDONLY);
    FAILS(record(g, F_SETLK, F_WRLCK, 0, 0), EBADF);
    /* Closing any descriptor of the file ends them all. */
    close(g);
    SEES(0, 0, "free");

    /* Another process: reading goes together, writing does not. A child has none of them. */
    CHECK(record(f, F_SETLK, F_RDLCK, 0, 0) == 0);
    if ((child = fork()) == 0) {
        failures = 0;
        CHECK(record(f, F_SETLK, F_RDLCK, 0, 0) == 0);
        FAILS(record(f, F_SETLK, F_WRLCK, 5, 1), EAGAIN);
        _exit(failures);
    }
    CHECK(ends_well(child));
    SEES(0, 0, "0+0 r"); /* and not the child's, which ended */

    /* Waiting, until the holder gives it up */
    CHECK(record(f, F_SETLK, F_WRLCK, 0, 0) == 0);
    if ((child = fork()) == 0) {
        write(p[1], "", 1);
        _exit(record(f, F_SETLKW, F_WRLCK, 3, 1) != 0);
    }
    until_it_waits(p[0]);
    CHECK(waitpid(child, NULL, WNOHANG) == 0);
    CHECK(record(f, F_SETLK, F_UNLCK, 3, 1) == 0 && ends_well(child));
    record(f, F_SETLK, F_UNLCK, 0, 0);

    /* or is killed; meanwhile a signal ends the waiting, or not with SA_RESTART */
    if ((other = fork()) == 0) {
        record(f, F_SETLK, F_WRLCK, 0, 0);
        g = open(path, O_RDWR);
        flock(g, LOCK_EX);
        write(p[1], "", 1);
        for (;;) pause();
    }
    until_it_waits(p[0]);
    for (int restart = 0; restart < 2; restart++) {
        struct sigaction act = { .sa_handler = nothing, .sa_flags = restart ? SA_RESTART : 0 };
        for (int whole = 0; whole < 2; whole++) {
            if ((child = fork()) == 0) {
                sigaction(SIGUSR1, &act, NULL);
                g = open(path, O_RDWR);
                write(p[1], "", 1);
                int r = whole ? flock(g, LOCK_SH) : record(g, F_SETLKW, F_RDLCK, 0, 0);
                _exit(restart ? r != 0 : r != -1 || errno != EINTR);
            }
            until_it_waits(p[0]);
            kill(child, SIGUSR1);
            if (restart) {
                usleep(50000);
                CHECK(waitpid(child, NULL, WNOHANG) == 0);
                if (whole) { kill(other, SIGKILL); waitpid(other, NULL, 0); }
                else { kill(child, SIGKILL); waitpid(child, NULL, 0); continue; }
            }
            CHECK(ends_well(child));
        }
    }

    /* Two that wait for each other: the second is told. */
    CHECK(record(f, F_SETLK, F_WRLCK, 0, 1) == 0);
    if ((child = fork()) == 0) {
        CHECK(record(f, F_SETLK, F_WRLCK, 1, 1) == 0);
        write(p[1], "", 1);
        _exit(record(f, F_SETLKW, F_WRLCK, 0, 1) != 0);
    }
    until_it_waits(p[0]);
    FAILS(record(f, F_SETLKW, F_WRLCK, 1, 1), EDEADLK);
    CHECK(record(f, F_SETLK, F_UNLCK, 0, 1) == 0 && ends_well(child));

    /* Those of an open file, also of one process with two. Shared by dup and fork. */
    holder = -1;
    g = open(path, O_RDWR);
    CHECK(record(f, F_OFD_SETLK, F_WRLCK, 0, 5) == 0 && record(g, F_OFD_SETLK, F_WRLCK, 5, 5) == 0);
    FAILS(record(g, F_OFD_SETLK, F_RDLCK, 4, 1), EAGAIN);
    FAILS(record(g, F_SETLK, F_RDLCK, 4, 1), EAGAIN);
    SEES(0, 0, "0+5 w");
    int copy = dup(f);
    close(f);
    SEES(0, 0, "0+5 w");
    if ((child = fork()) == 0) _exit(record(copy, F_OFD_SETLK, F_UNLCK, 0, 2) != 0);
    CHECK(ends_well(child));
    SEES(0, 0, "2+3 w");
    close(copy);
    SEES(0, 0, "5+5 w");
    close(g);
    SEES(0, 0, "free");

    /* flock: whole files, and nothing to do with the others */
    f = open(path, O_RDONLY);
    g = open(path, O_RDWR);
    CHECK(flock(f, LOCK_EX) == 0 && record(g, F_SETLK, F_WRLCK, 0, 0) == 0);
    FAILS(flock(g, LOCK_SH | LOCK_NB), EWOULDBLOCK);
    CHECK(flock(f, LOCK_SH) == 0 && flock(g, LOCK_SH | LOCK_NB) == 0);
    FAILS(flock(f, LOCK_EX | LOCK_NB), EWOULDBLOCK);
    CHECK(flock(g, LOCK_EX | LOCK_NB) == 0); /* f has lost its own by trying */
    FAILS(flock(f, 77), EINVAL);
    if ((child = fork()) == 0) {
        close(g); /* the parent still has it */
        FAILS(flock(f, LOCK_SH | LOCK_NB), EWOULDBLOCK);
        write(p[1], "", 1);
        _exit(flock(f, LOCK_EX) != 0 || failures);
    }
    until_it_waits(p[0]);
    /* The file stays the same one without its name. */
    CHECK(unlink(path) == 0);
    usleep(50000);
    CHECK(waitpid(child, NULL, WNOHANG) == 0);
    FAILS(flock(f, LOCK_SH | LOCK_NB), EWOULDBLOCK);
    CHECK(put(path, "another") && (copy = open(path, O_RDWR)) >= 0 && flock(copy, LOCK_EX | LOCK_NB) == 0);
    close(g);
    CHECK(ends_well(child));
    close(copy);
    close(f);
    CHECK(unlink(path) == 0);
    close(p[0]);
    close(p[1]);
}

static void space(void)
{
    struct statvfs before, during, after;
    CHECK(statvfs(".", &before) == 0 && before.f_blocks > 0 && before.f_bfree > 0);
    int f = open("room", O_WRONLY | O_CREAT, 0644);
    for (int i = 0; i < 16; i++) CHECK(write(f, block, sizeof block) == sizeof block);
    CHECK(statvfs(".", &during) == 0 && before.f_bfree - during.f_bfree >= (1 << 20) / before.f_bsize);
    unlink("room"); /* its space is free only when it is closed */
    CHECK(statvfs(".", &after) == 0 && after.f_bfree == during.f_bfree);
    close(f);
    CHECK(statvfs(".", &after) == 0 && after.f_bfree == before.f_bfree);
}

static int run(const char *path, char *const argv[], char *out, size_t size)
{
    int p[2], status = -1;
    pipe(p);
    if (fork() == 0) {
        dup2(p[1], 1);
        close(p[0]);
        close(p[1]);
        execv(path, argv);
        _exit(127);
    }
    close(p[1]);
    size_t n = 0;
    for (ssize_t r; n < size - 1 && (r = read(p[0], out + n, size - 1 - n)) > 0;) n += r;
    out[n] = 0;
    close(p[0]);
    wait(&status);
    return WIFEXITED(status) ? WEXITSTATUS(status) : -1;
}

static void scripts(const char *self)
{
    char text[128], out[256];
    char *argv[] = { "script", "last", NULL };
    snprintf(text, sizeof text, "#! %s show me\nnothing\n", self);
    CHECK(put("script", text) && chmod("script", 0755) == 0);
    CHECK(run("./script", argv, out, sizeof out) == 0 && strcmp(out, "[show me][./script][last]") == 0);
    CHECK(put("again", "#!./script\n") && run("./again", argv, out, sizeof out) == 0);
    CHECK(strcmp(out, "[show me][./script][./again][last]") == 0);
    CHECK(put("bad", "#!/no/such\n") && run("./bad", argv, out, sizeof out) == 127);
}

static void devices(void)
{
    unsigned char a[32] = { 1 }, b[32] = { 1 };
    struct stat st;
    int f = open("/dev/zero", O_RDONLY);
    CHECK(read(f, a, sizeof a) == sizeof a && !a[0] && !a[31]);
    close(f);
    f = open("/dev/urandom", O_RDONLY);
    CHECK(read(f, a, sizeof a) == sizeof a && read(f, b, sizeof b) == sizeof b && memcmp(a, b, sizeof a));
    close(f);
    CHECK(stat("/dev/null", &st) == 0 && S_ISCHR(st.st_mode) && stat("/dev", &st) == 0 && S_ISDIR(st.st_mode));
    FAILS(open("/dev/nothing", O_RDWR), ENOENT);
}

/* What ssh does to ask for a passphrase and to show what the server says. */
static void terminal(void)
{
    char c = 0;
    int f = open("/dev/tty", O_RDWR), out = dup(1);
    CHECK(f >= 0 && isatty(f) && out > 2);
    CHECK(fcntl(f, F_SETFL, O_NONBLOCK) == 0 && (fcntl(f, F_GETFL) & O_NONBLOCK));
    FAILS(read(f, &c, 1), EAGAIN);
    CHECK(fcntl(f, F_SETFL, 0) == 0 && !(fcntl(f, F_GETFL) & O_NONBLOCK));
    CHECK(write(out, "through a copy\n", 15) == 15 && write(f, "press k\n", 8) == 8);
    CHECK(read(f, &c, 1) == 1 && c == 'k');
    close(f);
    close(out);
}

static void check(void)
{
    struct stat a;
    char buf[256];
    CHECK(holds("hard", "both") && holds("chain2", "both") && holds("dir/f", "deep") && holds("moved", "long"));
    CHECK(readlink("moved", buf, sizeof buf) == 150);
    CHECK(stat("from-at", &a) == 0 && a.st_mtime == 1234567890 && (a.st_mode & 0777) == 0640 && a.st_nlink == 2);
    int f = open("big", O_RDONLY), good = 1;
    for (int i = 0; i < 80; i++)
        good &= read(f, block, sizeof block) == sizeof block && block[9] == (char)(i * 31 + 1) && !memcmp(block, block + 1, sizeof block - 1);
    CHECK(good && read(f, block, 1) == 0);
    close(f);
}

/* Round n leaves the file f-n and takes f-(n-8) away; before that it writes its number
 * into a log, as databases do. So if there is a f-n, all before it must be right as well. */
static void crash(int rounds)
{
    char name[64], old[64];
    CHECK(mkdir("/crash", 0755) == 0 && chdir("/crash") == 0);
    int log = open("log", O_RDWR | O_CREAT, 0644), nameless = open("nameless", O_RDWR | O_CREAT, 0644);
    memset(block, 0, sizeof block);
    CHECK(write(log, block, sizeof block) == sizeof block && fsync(log) == 0);
    CHECK(unlink("nameless") == 0);
    for (int n = 1; n <= rounds; n++) {
        CHECK(pwrite(log, &n, sizeof n, n * 512 % 65536) == sizeof n && fdatasync(log) == 0);
        int f = open("new", O_WRONLY | O_CREAT | O_TRUNC, 0644);
        memset(block, 'a' + n % 26, sizeof block);
        for (int i = 0; i <= n % 5; i++) CHECK(write(f, block, sizeof block) == sizeof block);
        CHECK(ftruncate(f, 1000 + n * 7919 % 60000) == 0);
        CHECK(write(nameless, block, 9000) == 9000);
        CHECK(fsync(f) == 0);
        close(f);
        sprintf(name, "f-%d", n);
        CHECK(rename("new", name) == 0);
        sprintf(name, "d-%d", n);
        sprintf(old, "d-%d/inside", n);
        CHECK(mkdir(name, 0755) == 0 && put(old, name));
        if (n > 8) {
            sprintf(name, "f-%d", n - 8);
            CHECK(unlink(name) == 0);
            sprintf(name, "d-%d/inside", n - 8);
            sprintf(old, "d-%d", n - 8);
            CHECK(unlink(name) == 0 && rmdir(old) == 0);
        }
        if (n % 3 == 0) sync();
    }
}

int main(int argc, char **argv)
{
    if (argc > 1 && strncmp(argv[1], "show", 4) == 0) {
        for (int i = 1; i < argc; i++) printf("[%s]", argv[i]);
        return 0;
    }
    if (argc > 1 && strcmp(argv[1], "check") == 0) {
        CHECK(chdir("/disktest") == 0);
        check();
    } else if (argc > 2 && strcmp(argv[1], "crash") == 0) {
        crash(atoi(argv[2]));
    } else if (argc > 1 && strcmp(argv[1], "tty") == 0) {
        terminal();
    } else {
        CHECK(mkdir("/disktest", 0755) == 0 && chdir("/disktest") == 0);
        RUN(links());
        RUN(directories());
        RUN(relative());
        RUN(new_files());
        RUN(user());
        RUN(permissions());
        RUN(setuid_programs());
        RUN(big_files());
        RUN(space());
        RUN(nameless());
        RUN(locks("locked"));
        RUN(locks("/tmp/disktest.lock"));
        RUN(scripts("/bin/disktest"));
        RUN(devices());
        CHECK(symlink("hard", "chain2") == 0);
        check();
    }
    puts(failures ? "disktest: FAILED" : "disktest: ALL OK");
    return failures != 0;
}
