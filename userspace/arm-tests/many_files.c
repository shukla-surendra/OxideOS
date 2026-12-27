/* Files and directories, on the root disk and in /tmp. */
#include "oxide.h"
#define SIZE (1 << 20)
enum { READ_ONLY, WRITE_ONLY, BOTH, NEW = 0x40 | 0x200 };

static unsigned char data[SIZE], back[SIZE];

static long size_of(const char *path) { long st[18]; return call(STAT, path, st) < 0 ? -1 : st[6]; }

static void in(const char *root)
{
    char dir[64], a[80], b[80];
    text(dir, "%s/c-files-%d", root, call(GETPID));
    text(a, "%s/a", dir); text(b, "%s/b", dir);
    EQUAL(call(MKDIR, dir, 0755), 0);
    CHECK(call(OPEN, a, READ_ONLY) < 0);

    ulong seed = call(GETPID) * 7919 + 1;
    for (int i = 0; i < SIZE; i += 8) *(ulong *)(data + i) = next(&seed);
    long f = call(OPEN, a, BOTH | NEW, 0644);
    CHECK(f >= 0);
    for (long at = 0, n; at < SIZE; at += n) { n = call(WRITE, f, data + at, SIZE - at < 7777 ? SIZE - at : 7777); if (n <= 0) { CHECK(!"write"); break; } }
    EQUAL(call(LSEEK, f, 0, 1), SIZE);
    EQUAL(call(LSEEK, f, 12345, 0), 12345);
    EQUAL(call(READ, f, back, 100), 100);
    CHECK(!memcmp(back, data + 12345, 100));
    EQUAL(call(PWRITE, f, "middle", 6, 500000), 6);
    memcpy(data + 500000, "middle", 6);
    EQUAL(call(PREAD, f, back, 6, 500000), 6);
    CHECK(!memcmp(back, "middle", 6));
    EQUAL(call(CLOSE, f), 0);
    CHECK(call(READ, f, back, 1) < 0);

    EQUAL(size_of(a), SIZE);
    EQUAL(call(RENAME, a, b), 0);
    EQUAL(size_of(a), -1);
    f = call(OPEN, b, BOTH);
    long got = 0;
    for (long n; (n = call(READ, f, back + got, 65536 < SIZE - got ? 65536 : SIZE - got)) > 0;) got += n;
    EQUAL(got, SIZE);
    CHECK(!memcmp(back, data, SIZE));
    EQUAL(call(FTRUNCATE, f, 1000), 0);
    EQUAL(size_of(b), 1000);
    call(CLOSE, f);

    CHECK(call(RMDIR, dir) < 0); /* not empty */
    EQUAL(call(UNLINK, b), 0);
    EQUAL(call(RMDIR, dir), 0);
    CHECK(call(MKDIR, "/no/such/place", 0755) < 0);
}

int main(int argc, char **argv) { in(""); in("/tmp"); return 0; }
