#!/usr/bin/env python3
"""Test of `pkg` against a package repository made here, without the internet.

Makes a signing key, a few packages and an index in Alpine's format, serves them
over HTTP from this machine, and drives `pkg` in the headless kernel: signature
checks, dependencies, installing, running what was installed, upgrading,
removing, and refusing anything that was tampered with.

Needs openssl, the musl cross compiler and e2fsprogs.

Usage: test-pkg.py ISO FRESH_EXT2_IMAGE [--log FILE] [--e2fsprogs DIR]
"""
import argparse, base64, gzip, hashlib, http.server, importlib.util, io, os
import shutil, subprocess, sys, tarfile, tempfile, threading, time

spec = importlib.util.spec_from_file_location("smoke", os.path.join(os.path.dirname(os.path.abspath(__file__)), "smoke-headless.py"))
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)

KEY = "test@example.org-1.rsa.pub"
CC = "x86_64-linux-musl-gcc"
LONG = "a-very-long-directory-name/" * 5 + "and-a-file-with-a-long-name-too.txt"


def tar_part(entries, end=False):
    """A gzip part of a package. entries: (name, bytes | ("link"|"hard", target) | None, mode)."""
    raw = io.BytesIO()
    t = tarfile.open(fileobj=raw, mode="w", format=tarfile.PAX_FORMAT)
    for name, body, mode in entries:
        e = tarfile.TarInfo(name)
        e.mode, e.mtime = mode, 1700000000
        if body is None:
            e.type = tarfile.DIRTYPE
        elif isinstance(body, tuple):
            e.type = tarfile.SYMTYPE if body[0] == "link" else tarfile.LNKTYPE
            e.linkname = body[1]
        else:
            e.size = len(body)
            e.pax_headers = {"APK-TOOLS.checksum.SHA1": hashlib.sha1(body).hexdigest()}
        t.addfile(e, io.BytesIO(body) if isinstance(body, bytes) else None)
    size = t.offset
    t.close()
    data = raw.getvalue()
    return gzip.compress(data if end else data[:size], 6)


def sign(data, key, name=KEY, scheme="RSA"):
    r = subprocess.run(["openssl", "dgst", "-sha256" if scheme == "RSA256" else "-sha1", "-sign", key], input=data, capture_output=True, check=True)
    return tar_part([(".SIGN.%s.%s" % (scheme, name), r.stdout, 0o644)]) + data


class Repository:
    def __init__(self, root, key):
        self.dir, self.key, self.records = os.path.join(root, "x86_64"), key, {}
        os.makedirs(self.dir)

    def add(self, name, version, files, depends="", provides="", scripts=()):
        data = tar_part(files, end=True)
        info = "pkgname = %s\npkgver = %s\ndatahash = %s\n" % (name, version, hashlib.sha256(data).hexdigest())
        control = tar_part([(".PKGINFO", info.encode(), 0o644)] + [(s, b"#!/bin/sh\nexit 1\n", 0o755) for s in scripts])
        apk = sign(control, self.key) + data
        with open(os.path.join(self.dir, "%s-%s.apk" % (name, version)), "wb") as f:
            f.write(apk)
        size = sum(len(b) for _, b, _ in files if isinstance(b, bytes))
        self.records[name] = "C:Q1%s\nP:%s\nV:%s\nA:x86_64\nS:%d\nI:%d\nT:Test package %s\nU:http://example.org\nL:MIT\nD:%s\np:%s\n" % (
            base64.b64encode(hashlib.sha1(control).digest()).decode(), name, version, len(apk), size, name, depends, provides)

    def index(self, name=KEY, scheme="RSA", key=None):
        text = "\n".join(self.records.values()) + "\n"
        body = tar_part([("DESCRIPTION", b"test", 0o644), ("APKINDEX", text.encode(), 0o644)], end=True)
        with open(os.path.join(self.dir, "APKINDEX.tar.gz"), "wb") as f:
            f.write(sign(body, key or self.key, name, scheme))


def compile_c(work, name, source, *flags):
    src, out = os.path.join(work, name + ".c"), os.path.join(work, name)
    with open(src, "w") as f:
        f.write(source)
    subprocess.run([CC, "-O2", "-o", out, src, *flags], check=True)
    with open(out, "rb") as f:
        return f.read()


# A program of 32 MB that looks at itself: it is read piece by piece, while it runs.
LOADED = r"""
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <poll.h>
#include <stdlib.h>
#include <sys/inotify.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/utsname.h>
#include <time.h>
#include <sys/wait.h>
#include <unistd.h>
#define MB (1 << 20)
#define CHECK(x) do { if (!(x)) { printf("%s: line %d: %s (errno %d)\n", argv[0], __LINE__, #x, errno); return 1; } } while (0)
static const char much[32 * MB] = { [0] = 1, [5 * MB + 7] = 2, [20 * MB] = 3, [32 * MB - 1] = 4 };
static char data[5000] = "begin", zeros[3 * MB];
int main(int argc, char **argv)
{
    const volatile char *m = much;
    int status;
    char me[100] = "";
    readlink("/proc/self/exe", me, 99);
    CHECK(m[0] == 1 && m[5 * MB + 7] == 2 && m[5 * MB + 8] == 0);
    CHECK(!strcmp(data, "begin") && data[4999] == 0);
    for (int i = 0; i < 3 * MB; i++) CHECK(zeros[i] == 0);
    if (argc > 1) return 7;
    /* What Python needs to remove a folder, to sleep and to copy a file. */
    struct stat a, b; struct timespec t, u; int dir = open("/opt", O_RDONLY | O_DIRECTORY);
    CHECK(!fstat(dir, &a) && !stat("/opt", &b) && a.st_ino == b.st_ino && a.st_dev == b.st_dev && a.st_mode == b.st_mode);
    clock_gettime(CLOCK_MONOTONIC, &t); t.tv_sec++;
    CHECK(!clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &t, 0) && !clock_gettime(CLOCK_MONOTONIC, &u));
    CHECK(u.tv_sec >= t.tv_sec && u.tv_sec <= t.tv_sec + 2);
    clock_gettime(CLOCK_REALTIME, &t); CHECK(!clock_nanosleep(CLOCK_REALTIME, TIMER_ABSTIME, &t, 0));
    /* What compilers and editors need: a name that they know, files in /tmp that are mapped,
       named pipes, processor time, and word of changes. */
    char got[100] = ""; struct utsname name; CHECK(!uname(&name) && !strcmp(name.sysname, "Linux"));
    int f = open("/tmp/mapped", O_RDWR | O_CREAT | O_TRUNC, 0600); CHECK(f >= 0 && !ftruncate(f, 5000));
    char *p = mmap(0, 5000, PROT_READ | PROT_WRITE, MAP_SHARED, f, 0); CHECK(p != MAP_FAILED);
    strcpy(p + 4090, "over the edge"); CHECK(!munmap(p, 5000) && pread(f, got, 14, 4090) == 14 && !strcmp(got, "over the edge"));
    CHECK(!fstat(f, &a) && a.st_mtime > 1700000000); close(f);
    unlink("/tmp/fifo"); CHECK(!mkfifo("/tmp/fifo", 0600) && !stat("/tmp/fifo", &a) && S_ISFIFO(a.st_mode));
    CHECK(open("/tmp/fifo", O_WRONLY | O_NONBLOCK) == -1 && errno == ENXIO);
    for (int round = 0; round < 2; round++) { /* each side waits for the other, once */
        if (!fork()) { if (round) sleep(1); f = open("/tmp/fifo", O_WRONLY); _exit(write(f, "hello", 5) != 5); }
        if (!round) sleep(1);
        f = open("/tmp/fifo", O_RDONLY); CHECK(read(f, got, 99) == 5 && read(f, got, 99) == 0); close(f);
        CHECK(wait(&status) > 0 && !status);
    }
    CHECK(!unlink("/tmp/fifo"));
    struct rusage used; if (!fork()) { for (volatile long i = 0; i < 60000000; i++); _exit(0); }
    CHECK(wait4(-1, &status, 0, &used) > 0 && used.ru_utime.tv_sec * 1000000 + used.ru_utime.tv_usec > 0 && used.ru_utime.tv_sec < 100);
    mkdir("/tmp/watched", 0700); f = inotify_init1(IN_NONBLOCK); CHECK(inotify_add_watch(f, "/tmp/watched", IN_CREATE | IN_CLOSE_WRITE | IN_MOVED_TO | IN_DELETE) == 1);
    _Alignas(8) char news[4096]; CHECK(read(f, news, 4096) == -1 && errno == EAGAIN);
    if (!fork()) { usleep(200000); close(open("/tmp/watched/a", O_WRONLY | O_CREAT, 0600)); rename("/tmp/watched/a", "/tmp/watched/b"); unlink("/tmp/watched/b"); _exit(0); }
    struct pollfd w = { f, POLLIN }; CHECK(poll(&w, 1, 5000) == 1); wait(0);
    unsigned want[] = { IN_CREATE, IN_CLOSE_WRITE, IN_MOVED_TO, IN_DELETE }; int n = read(f, news, 4096), i = 0;
    for (char *at = news; at < news + n; i++) { struct inotify_event *e = (void *)at; CHECK(i < 4 && e->mask == want[i] && !strcmp(e->name, i < 2 ? "a" : "b")); at += sizeof *e + e->len; }
    CHECK(i == 4 && !rmdir("/tmp/watched")); close(f);
    CHECK(syscall(SYS_listxattr, "/opt", me, 0) == -1 && errno == EOPNOTSUPP);
    /* The heap is behind it, and no part of it. */
    char *heap = (char *)syscall(SYS_brk, 0);
    CHECK(syscall(SYS_brk, heap + 4 * MB) == (long)heap + 4 * MB && (strstr(me, "mapped") || heap >= zeros + sizeof zeros));
    memset(heap, 9, 4 * MB);
    CHECK(zeros[3 * MB - 1] == 0 && m[20 * MB] == 3);
    for (int i = 0; i < 10; i++) {
        pid_t child = fork();
        strcpy(data, child ? "parent" : "child"); zeros[i * 5000] = 1;
        if (!child) { execl(me, me, "again", (char *)0); _exit(1); }
        CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 7 && !strcmp(data, "parent"));
    }
    if (strstr(me, "mapped")) {
        /* Nobody writes to what runs, but it can be replaced. */
        CHECK(open(me, O_WRONLY) == -1 && errno == ETXTBSY);
        CHECK(open(me, O_RDONLY | O_TRUNC) == -1 && truncate(me, 0) == -1 && errno == ETXTBSY);
        int f = open("/opt/new", O_CREAT | O_WRONLY, 0755);
        CHECK(f >= 0 && write(f, "#!/bin/sh\necho replaced\n", 24) == 24 && close(f) == 0 && rename("/opt/new", me) == 0);
        sync();
    }
    CHECK(m[20 * MB] == 3 && m[32 * MB - 1] == 4);
    for (int i = 20 * MB + 1; i < 32 * MB - 1; i += 4096) CHECK(m[i] == 0);
    printf("%s: as it should be\n", argv[0]);
    return 0;
}
"""


def add_packages(repo, work, version):
    lib = compile_c(work, "libgreet.so.1", 'const char *greeting(void) { return "library %s"; }' % version, "-shared", "-fPIC", "-Wl,-soname,libgreet.so.1")
    greet = compile_c(work, "greet", '#include <stdio.h>\nconst char *greeting(void);\nint main(void) {'
                      'char s[64] = ""; FILE *f = fopen("/etc/greet.conf", "r"); if (f) fgets(s, 64, f);'
                      'printf("program %s, %%s, %%s\\n", greeting(), s); return 0; }' % version, os.path.join(work, "libgreet.so.1"))
    full = version + "-r0"
    repo.add("libgreet", full, [("usr", None, 0o755), ("usr/lib", None, 0o755), ("usr/lib/libgreet.so.%s" % version, lib, 0o755),
                                ("usr/lib/libgreet.so.1", ("link", "libgreet.so.%s" % version), 0o777)], provides="so:libgreet.so.1=" + version)
    repo.add("greet", full, [
        ("etc", None, 0o755), ("etc/greet.conf", b"settings " + version.encode(), 0o600),
        ("usr", None, 0o755), ("usr/bin", None, 0o755), ("usr/bin/greet", greet, 0o755),
        ("usr/bin/greet-again", ("hard", "usr/bin/greet"), 0o755),
        ("usr/share", None, 0o755), ("usr/share/greet", None, 0o755),
        ("usr/share/greet/" + LONG, b"found the long name\n", 0o644),
        ("usr/share/greet/only-in-" + version, b"x", 0o644),
    ], depends="so:libgreet.so.1>=%s greet-data=%s" % (version, full), scripts=[".post-install"])
    repo.add("greet-data", full, [("usr", None, 0o755), ("usr/share", None, 0o755), ("usr/share/greet", None, 0o755),
                                  ("usr/share/greet/data", b"data " + version.encode() + b"\n", 0o644)])


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("iso")
    p.add_argument("disk")
    p.add_argument("--log", default="test-pkg.log")
    p.add_argument("--qemu", default="qemu-system-x86_64")
    p.add_argument("--nic", default="e1000")
    p.add_argument("--e2fsprogs", default="")
    p.add_argument("--boot-timeout", type=float, default=180)
    args = p.parse_args()
    args.root_disk = args.disk
    tool = lambda name: os.path.join(args.e2fsprogs, name)

    work = tempfile.mkdtemp(prefix="test-pkg-")
    server = None
    try:
        key, bad_key, pub = (os.path.join(work, n) for n in ("key", "bad-key", "pub"))
        for k in (key, bad_key):
            subprocess.run(["openssl", "genrsa", "-out", k, "2048"], check=True, capture_output=True)
        subprocess.run(["openssl", "rsa", "-in", key, "-pubout", "-out", pub], check=True, capture_output=True)

        served = os.path.join(work, "served")
        repo = Repository(served, key)
        add_packages(repo, work, "1.0")
        big = hashlib.shake_128(b"big").digest(12 << 20) + b"\0" * (12 << 20)
        repo.add("big", "1-r0", [("opt", None, 0o755), ("opt/big", big, 0o644)] + [("opt/small-%d" % i, b"%d" % i, 0o644) for i in range(300)])
        repo.add("loaded", "1-r0", [("opt", None, 0o755), ("opt/mapped", compile_c(work, "mapped", LOADED, "-fPIE", "-pie"), 0o755),
                                    ("opt/fixed", compile_c(work, "fixed", LOADED, "-static", "-no-pie"), 0o755)])
        repo.add("broken", "1-r0", [("opt", None, 0o755), ("opt/broken", b"broken", 0o644)], depends="so:nowhere.so.9")
        repo.add("rival", "1-r0", [("usr", None, 0o755), ("usr/bin", None, 0o755), ("usr/bin/greet", b"mine now", 0o755)], depends="")
        repo.add("tampered", "1-r0", [("opt", None, 0o755), ("opt/tampered", b"original", 0o644)])
        repo.add("swapped", "1-r0", [("opt", None, 0o755), ("opt/swapped", b"original", 0o644)])
        repo.add("evil", "1-r0", [("../evil", b"out", 0o644)])
        repo.index()
        # Other contents behind the right control part, and a whole other package.
        path = os.path.join(repo.dir, "tampered-1-r0.apk")
        with open(path, "rb") as f:
            whole = f.read()
        with open(path, "wb") as f:
            f.write(whole[:whole.rindex(b"\x1f\x8b\x08")] + tar_part([("opt/tampered", b"changed!", 0o644)], end=True))
        shutil.copy(os.path.join(repo.dir, "greet-data-1.0-r0.apk"), os.path.join(repo.dir, "swapped-1-r0.apk"))

        broken = []

        class Handler(http.server.SimpleHTTPRequestHandler):
            def __init__(self, *a):
                super().__init__(*a, directory=served)

            def do_GET(self):
                # The first download of this one breaks off.
                if "/libgreet-" in self.path and not broken:
                    broken.append(1)
                    with open(self.translate_path(self.path), "rb") as f:
                        data = f.read()
                    self.send_response(200)
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data[:len(data) // 2])
                    return
                super().do_GET()

            def log_message(self, *a):
                pass

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        repos = os.path.join(work, "repositories")
        with open(repos, "w") as f:
            f.write("# test\nhttp://10.0.2.2:%d/\n" % server.server_port)
        commands = "mkdir /etc\nmkdir /etc/apk\nmkdir /etc/apk/keys\nwrite %s /etc/apk/repositories\nwrite %s /etc/apk/keys/%s\n" % (repos, pub, KEY)
        subprocess.run([tool("debugfs"), "-w", "-f", "-", args.disk], input=commands.encode(), check=True, capture_output=True)

        s = smoke.Serial(smoke.qemu_cmd(args), args.log)
        try:
            s.expect(b"Root filesystem: ext2", args.boot_timeout, "the ext2 root to mount")
            s.expect(b"headless console", args.boot_timeout, "the headless console")
            s.expect(smoke.PROMPT, 30, "the shell prompt")

            def run(line, *outputs, without=(), timeout=60):
                start = s.pos
                s.send(line.encode() + b"\r")
                s.expect_echo(line.encode(), 10)
                s.expect(b"\n", 10, "the end of the line")
                for o in outputs:
                    s.expect(o.encode(), timeout, "the output of %r" % line)
                s.expect(smoke.PROMPT, timeout, "the prompt after %r" % line)
                for w in without:
                    if w.encode() in s.buf[start + len(line):s.pos]:
                        raise smoke.Failure("%r printed %r" % (line, w))

            step = lambda t: print("pkg: " + t, flush=True)
            step("lists and searching")
            run("pkg search greet", "run: pkg update")
            run("pkg update", "10 packages, signature verified")
            run("pkg search greet", "greet 1.0-r0 - Test package greet", "libgreet")
            run("pkg search nothing-like-it", "nothing found")
            run("pkg info greet", "License: MIT", "Installed: no")

            step("installing, with what it needs")
            run("pkg install greet", "3 packages to install", "trying again", "setup script was not run", "Done.")
            run("greet", "program 1.0, library 1.0, settings 1.0")
            run("/usr/bin/greet-again", "program 1.0")
            run("cat /usr/share/greet/" + LONG, "found the long name")
            run("pkg list", "greet 1.0-r0", "greet-data 1.0-r0", "libgreet 1.0-r0")
            run("pkg files libgreet", "/usr/lib/libgreet.so.1.0", "/usr/lib/libgreet.so.1")
            run("pkg install greet", "Already installed.")

            step("refusing what cannot be right")
            run("pkg install broken", "needs so:nowhere.so.9")
            run("pkg install missing", "there is no package missing")
            run("pkg install tampered", "cannot be trusted: its contents are damaged")
            run("pkg install swapped", "cannot be trusted: it is not the package")
            run("pkg install evil", "strange name: ../evil")
            run("cat /opt/tampered", "not found")
            run("pkg list", "libgreet", without=("tampered", "swapped", "evil"))
            run("pkg install rival", "left /usr/bin/greet as it is: it belongs to greet")
            run("greet", "program 1.0")
            run("pkg remove rival", "Removing rival")
            run("greet", "program 1.0")

            step("a large package")
            start = time.monotonic()
            run("pkg install big", "100%", "Done.", timeout=120)
            print("pkg:   %.1fs for %d MB" % (time.monotonic() - start, len(big) >> 20))

            step("programs that are read while they run")
            run("pkg install loaded", "Done.", timeout=120)
            run("/opt/fixed", "/opt/fixed: as it should be")
            run("/opt/mapped", "/opt/mapped: as it should be")
            run("/opt/mapped", "replaced")

            step("upgrading, with settings that were changed")
            run("echo my settings > /etc/greet.conf")
            add_packages(repo, work, "1.1")
            repo.index(scheme="RSA256")
            run("pkg update", "signature verified")
            run("pkg upgrade", "3 packages to install", "kept your /etc/greet.conf", "Done.")
            run("greet", "program 1.1, library 1.1, my settings")
            run("cat /etc/greet.conf.apk-new", "settings 1.1")
            run("cat /usr/share/greet/only-in-1.0", "not found")
            run("pkg upgrade", "Everything is up to date.")

            step("lists with a wrong or unknown signature")
            repo.index(key=bad_key)
            run("pkg update", "cannot be trusted: its signature by", "is wrong")
            repo.index(name="../../x.rsa.pub")
            run("pkg update", "names no proper key")
            run("pkg info greet", "greet 1.1-r0", "Installed: 1.1-r0")

            step("removing")
            run("pkg remove libgreet", "libgreet stays: other packages need it")
            run("pkg remove greet", "Removing greet 1.1-r0", "Removing greet-data", "Removing libgreet")
            run("greet", without=("program",))
            run("ls /usr/share", without=("greet",))
            run("pkg list", "big 1-r0", without=("greet",))
            run("sync")
        finally:
            s.close()
        r = subprocess.run([tool("e2fsck"), "-fn", args.disk], capture_output=True, text=True)
        if r.returncode:
            raise smoke.Failure("the disk is damaged:\n" + r.stdout)
        got = os.path.join(work, "big")
        subprocess.run([tool("debugfs"), "-R", "dump /opt/big " + got, args.disk], check=True, capture_output=True)
        with open(got, "rb") as f:
            if f.read() != big:
                raise smoke.Failure("the large file is not what was packed")
    except smoke.Failure as e:
        print("pkg: FAIL: %s (transcript in %s)" % (e, args.log), file=sys.stderr)
        return 1
    finally:
        if server:
            server.shutdown()
        shutil.rmtree(work)
    print("pkg: PASS (transcript in %s)" % args.log)
    return 0


if __name__ == "__main__":
    sys.exit(main())
