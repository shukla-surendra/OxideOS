#!/usr/bin/env python3
"""Test of `oci`, which runs container images, against a registry made here.

Makes a small image in the OCI format, serves it over HTTP from this machine, and
drives `oci` in the headless kernel: checksums, layers and what they remove, what
a container sees and may change, ports, stopping, restarting and removing.

Needs the musl cross compiler and e2fsprogs.

Usage: test-oci.py ISO FRESH_EXT2_IMAGE [--log FILE] [--e2fsprogs DIR]
"""
import argparse, base64, gzip, hashlib, http.server, importlib.util, io, json, os
import shutil, socket, subprocess, sys, tarfile, tempfile, threading, time, urllib.request

spec = importlib.util.spec_from_file_location("smoke", os.path.join(os.path.dirname(os.path.abspath(__file__)), "smoke-headless.py"))
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)

CC = "x86_64-linux-musl-gcc"
# One program for everything the containers do; its first argument says what.
PROGRAM = r"""
#include <arpa/inet.h>
#include <ctype.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <netdb.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/sysinfo.h>
#include <sys/wait.h>
#include <unistd.h>

static void show(const char *path) {
    char b[200]; int f = open(path, O_RDONLY), n = f < 0 ? -1 : read(f, b, sizeof b - 1);
    if (n < 0) { printf("%s: %s\n", path, strerror(errno)); return; }
    b[n] = 0; printf("%s: %s\n", path, b); close(f);
}
static void save(int s) { (void)s; sleep(1); int f = open("/data/saved", O_WRONLY | O_CREAT, 0644); write(f, "all of it", 9); fsync(f); _exit(0); }
/* Use so many megabytes. */
static void eat(int mb) {
    for (int i = 1; i <= mb; i++) {
        char *p = malloc(1 << 20);
        if (!p) { printf("refused at %d\n", i); return; }
        memset(p, i, 1 << 20);
    }
    printf("ate %d\n", mb);
}
static void end(int s) { (void)s; write(1, "asked to end\n", 13); _exit(0); }

int main(int argc, char **argv) {
    const char *what = argc > 1 ? argv[1] : "";
    setvbuf(stdout, 0, _IONBF, 0);
    if (!strcmp(what, "about")) {
        char dir[200], host[100]; gethostname(host, sizeof host);
        printf("dir %s user %d:%d host %s FROM_IMAGE=%s MINE=%s\n", getcwd(dir, sizeof dir), getuid(), getgid(), host, getenv("FROM_IMAGE"), getenv("MINE"));
    } else if (!strcmp(what, "show")) {
        for (int i = 2; i < argc; i++) show(argv[i]);
    } else if (!strcmp(what, "procs")) { /* what /proc tells of programs */
        char exe[100] = "", cwd[100] = "", line[100]; int n = 0, mine = 0; struct dirent *e; DIR *d = opendir("/proc");
        while ((e = readdir(d))) if (isdigit(e->d_name[0])) { n++; mine += atoi(e->d_name) == getpid(); }
        readlink("/proc/self/exe", exe, 99); readlink("/proc/self/cwd", cwd, 99);
        printf("%d program, mine %d, exe %s, cwd %s\n", n, mine, exe, cwd);
        for (int p = 1, hit = 0; p <= 64; p++) { sprintf(line, "/proc/%d/stat", p); if (p != getpid() && !access(line, F_OK) && !hit++) printf("reads of process %d\n", p); }
        FILE *f = fopen("/proc/self/maps", "r"); int stack = 0;
        while (f && fgets(line, sizeof line, f)) stack |= !!strstr(line, "[stack]");
        struct stat a; int l = !lstat("/proc/self/exe", &a) && S_ISLNK(a.st_mode);
        struct sysinfo i; sysinfo(&i); sprintf(line, "/proc/self/task/%d/stat", getpid());
        printf("stack %d link %d threads %d memory %d\n", stack, l, !access(line, R_OK), i.totalram > i.freeram && i.freeram > 1 << 20 && i.procs == 1); show("/proc/mounts");
    } else if (!strcmp(what, "write")) {
        int f = open(argv[2], O_WRONLY | O_CREAT | O_TRUNC, 0644);
        if (f < 0) { printf("%s: %s\n", argv[2], strerror(errno)); return 1; }
        write(f, argv[3], strlen(argv[3])); close(f); show(argv[2]);
    } else if (!strcmp(what, "escape")) {
        symlink("/etc/outside", "/link"); show("/link");
        show("/../../../../etc/outside"); chdir("/"); chdir(".."); show("etc/outside");
        for (int p = 1, hit = 0; p <= 64; p++) if (p != getpid() && !kill(p, 0) && !hit++) printf("sees process %d\n", p);
        printf("escape done\n");
    } else if (!strcmp(what, "users")) { /* as root: files; then what others may do with them */
        int st; gid_t g[1] = { 30 };
        umask(0); mkdir("/work", 0755); chown("/work", 7, 7); mkdir("/work/dark", 0700);
        close(open("/work/secret", O_WRONLY | O_CREAT, 0600)); close(open("/tmp/roots", O_WRONLY | O_CREAT, 0666));
        for (int uid = 7; uid <= 1000; uid += 993) {
            if (!fork()) {
                struct stat a;
                setgroups(1, g); setgid(uid); setuid(uid);
                printf("user %d:", getuid());
                if (open("/work/secret", O_RDONLY) < 0) printf(" secret");
                if (chdir("/work/dark") < 0) printf(" dark");
                if (open("/etc/note", O_WRONLY) < 0) printf(" note");
                if (unlink("/tmp/roots") < 0) printf(" tmp");
                if (setuid(0) < 0) printf(" root");
                printf(" refused, work %s", open("/work/mine", O_WRONLY | O_CREAT | O_EXCL, 0644) >= 0 && !stat("/work/mine", &a) && a.st_uid == uid ? "allowed" : "refused");
                printf(", tmp %s.\n", open(uid == 7 ? "/tmp/a" : "/tmp/b", O_WRONLY | O_CREAT, 0644) >= 0 ? "allowed" : "refused");
                return 0;
            }
            wait(&st);
        }
    } else if (!strcmp(what, "mode")) {
        if (chmod(argv[2], strtol(argv[3], 0, 8))) perror(argv[2]);
    } else if (!strcmp(what, "groups")) {
        gid_t g[32]; int n = getgroups(32, g); printf("groups of %d:%d:", getuid(), getgid());
        for (int i = 0; i < n; i++) printf(" %d", g[i]);
        printf(".\n");
    } else if (!strcmp(what, "exit")) {
        return atoi(argv[2]);
    } else if (!strcmp(what, "eat")) {
        eat(atoi(argv[2])); if (argc > 3) sleep(atoi(argv[3]));
    } else if (!strcmp(what, "feed")) { /* a child, twice, while this one has a little */
        eat(10);
        for (int i = 0; i < 2; i++) {
            int st, p = fork();
            if (!p) { eat(atoi(argv[2])); return 0; }
            waitpid(p, &st, 0); printf("child %d: signal %d\n", i, WTERMSIG(st));
        }
    } else if (!strcmp(what, "save")) {
        signal(SIGTERM, save); printf("ready\n"); while (1) pause();
    } else if (!strcmp(what, "leave")) {
        if (!fork()) { sleep(100); return 0; }
        printf("leaving a child\n");
    } else if (!strcmp(what, "serve")) {
        signal(SIGTERM, end); signal(SIGPIPE, SIG_IGN);
        struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(80) };
        if (argc > 2) a.sin_addr.s_addr = inet_addr(argv[2]);
        int s = socket(AF_INET, SOCK_STREAM, 0), c;
        if (bind(s, (void *)&a, sizeof a) || listen(s, 16)) { perror("bind"); return 1; }
        socklen_t n = sizeof a; getsockname(s, (void *)&a, &n);
        printf("serving port %d\n", ntohs(a.sin_port));
        while ((c = accept(s, 0, 0)) >= 0 || errno == EINTR) {
            char b[2000]; const char *r = "HTTP/1.0 200 OK\r\nContent-Length: 14\r\n\r\nfrom container";
            if (c < 0) continue;
            n = sizeof a; getpeername(c, (void *)&a, &n);
            printf("asked by %s\n", inet_ntoa(a.sin_addr));
            read(c, b, sizeof b); write(c, r, strlen(r)); close(c);
        }
    } else if (!strcmp(what, "get")) {
        struct addrinfo hint = { .ai_family = AF_INET, .ai_socktype = SOCK_STREAM }, *r;
        char b[200]; int n, e = getaddrinfo(argv[2], argv[3], &hint, &r), s = socket(AF_INET, SOCK_STREAM, 0);
        if (e) { printf("%s: %s\n", argv[2], gai_strerror(e)); return 1; }
        if (connect(s, r->ai_addr, r->ai_addrlen)) { printf("%s: %s\n", argv[2], strerror(errno)); return 1; }
        write(s, "GET / HTTP/1.0\r\n\r\n", 18);
        while ((n = read(s, b, sizeof b - 1)) > 0) { b[n] = 0; printf("%s says %s\n", argv[2], strstr(b, "from") ? "from container" : "?"); }
    }
    return 0;
}
"""


def layer(entries):
    """A compressed layer. entries: (name, bytes | ("link", target) | None)."""
    raw = io.BytesIO()
    with tarfile.open(fileobj=raw, mode="w", format=tarfile.PAX_FORMAT) as t:
        for name, body in entries:
            e = tarfile.TarInfo(name)
            e.mode = 0o755
            if body is None:
                e.type = tarfile.DIRTYPE
            elif isinstance(body, tuple):
                e.type, e.linkname = tarfile.SYMTYPE, body[1]
            else:
                e.size = len(body)
            t.addfile(e, io.BytesIO(body) if isinstance(body, bytes) else None)
    return gzip.compress(raw.getvalue(), mtime=0)


class Registry(http.server.BaseHTTPRequestHandler):
    blobs, tags, basic = {}, {}, False
    # What goes wrong with the next requests whose path has this text, and the `Range` of each of them.
    trouble, asked = ("", []), []

    @classmethod
    def blob(cls, data):
        digest = "sha256:" + hashlib.sha256(data).hexdigest()
        cls.blobs[digest] = data
        return digest

    @classmethod
    def image(cls, name, layers, settings, damage=False):
        kind = "application/vnd.oci.image."
        entry = lambda data, media: {"mediaType": kind + media, "digest": cls.blob(data), "size": len(data)}
        config = json.dumps({"architecture": "amd64", "os": "linux", "config": settings,
                             "rootfs": {"type": "layers", "diff_ids": ["sha256:" + hashlib.sha256(gzip.decompress(l)).hexdigest() for l in layers]}}).encode()
        manifest = json.dumps({"schemaVersion": 2, "mediaType": kind + "manifest.v1+json", "config": entry(config, "config.v1+json"),
                               "layers": [entry(l, "layer.v1.tar+gzip") for l in layers]}).encode()
        if damage:
            digest = cls.blob(layers[-1])
            cls.blobs[digest] = layers[-1][:-1] + bytes([layers[-1][-1] ^ 1])
        # As most images: a list, with one for another machine in front.
        other = {**entry(b"{}", "manifest.v1+json"), "platform": {"architecture": "arm64", "os": "linux"}}
        this = {**entry(manifest, "manifest.v1+json"), "platform": {"architecture": "amd64", "os": "linux"}}
        cls.tags[name] = json.dumps({"schemaVersion": 2, "mediaType": kind + "index.v1+json", "manifests": [other, this]}).encode()

    def do_GET(self):
        # The images `basic` and `bearer` are private, in the two ways that there are; `public` needs a pass.
        account = "Basic " + base64.b64encode(b"tester:right:one").decode()
        given, host = self.headers.get("Authorization"), self.headers["Host"]
        parts = self.path.split("/")  # /v2/NAME/manifests|blobs/REFERENCE
        data = kind = None
        if parts[1].startswith("token"):
            # As on Docker Hub, everybody gets a pass for a public image, but not with a wrong account.
            ok = given == account or given is None and "repository:public:pull" in self.path
            self.send_response(200 if ok else 401)
            data = json.dumps({"token": "pass" + ("-bearer" if "repository:bearer:pull" in self.path else "-public" if "repository:public:pull" in self.path else "")}).encode() if ok else b"{}"
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        if parts[1] == "v2" and parts[2] in ("", "basic", "bearer", "public"):
            private = {"basic": account, "bearer": "Bearer pass-bearer", "public": "Bearer pass-public", "": account if self.basic else "Bearer pass"}[parts[2]]
            if given != private:
                self.send_response(401)
                basic = parts[2] == "basic" or not parts[2] and self.basic
                self.send_header("WWW-Authenticate", 'Basic realm="x",service="y"' if basic else 'Bearer realm="http://%s/token",service="here"' % host)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if not parts[2]:
                data = b"{}"
        if len(parts) == 5 and parts[1] == "v2":
            data = self.blobs.get(parts[4]) or (self.tags.get(parts[2] + ":" + parts[4]) if parts[3] == "manifests" else None)
            if parts[3] == "manifests" and data:
                kind = json.loads(data).get("mediaType")
        where, todo = self.trouble
        what = None
        if where and where in self.path:
            self.asked.append(self.headers.get("Range"))
            what = todo.pop(0) if todo else None
        if what == "mute":  # takes the request and says nothing
            time.sleep(60)
            return
        if what == "busy":
            self.send_error(503)
            return
        begin, whole = 0, len(data or b"")
        if data and self.headers.get("Range") and what != "deaf":
            begin = int(self.headers["Range"].split("=")[1].rstrip("-"))
            data = data[begin:]
        self.send_response(404 if data is None else 206 if begin else 200)
        if begin:
            self.send_header("Content-Range", "bytes %d-%d/%d" % (begin, whole - 1, whole))
        self.send_header("Content-Type", kind or "application/octet-stream")
        self.send_header("Content-Length", str(len(data or b"")))
        self.end_headers()
        if what in ("silent", "cut", "trickle"):
            half = len(data) // 2
            self.wfile.write(data[:half])
            self.wfile.flush()
            try:
                for i in range(0 if what == "cut" else 90):
                    if what == "trickle":
                        self.wfile.write(data[half + i:half + i + 1])
                    time.sleep(1)
            except OSError:
                pass  # the other end had enough
            self.close_connection = True
            return
        self.wfile.write(data or b"")

    def log_message(self, *a):
        pass


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("iso")
    p.add_argument("disk")
    p.add_argument("--log", default="test-oci.log")
    p.add_argument("--qemu", default="qemu-system-x86_64")
    p.add_argument("--nic", default="e1000")
    p.add_argument("--e2fsprogs", default="")
    p.add_argument("--boot-timeout", type=float, default=180)
    args = p.parse_args()
    args.root_disk = args.disk
    tool = lambda name: os.path.join(args.e2fsprogs, name)

    work = tempfile.mkdtemp(prefix="test-oci-")
    server = None
    try:
        source, program = os.path.join(work, "p.c"), os.path.join(work, "p")
        with open(source, "w") as f:
            f.write(PROGRAM)
        subprocess.run([CC, "-static", "-O1", "-o", program, source], check=True)
        with open(program, "rb") as f:
            code = f.read()
        base = layer([("bin", None), ("bin/try", code), ("etc", None), ("etc/note", b"first"), ("etc/gone", b"x"),
                      ("etc/passwd", b"root:x:0:0::/:/bin/try\nweb:x:70:71::/:/bin/try\n"), ("etc/group", b"web:x:71:\ndata:x:80:web\nmore:x:81:a,web\nno:x:82:webs\n"),
                      ("old", None), ("old/a", b"a"), ("srv", None), ("etc/abs", ("link", "/etc/note"))])
        top = layer([("etc/note", b"second"), ("etc/.wh.gone", b""), ("old/.wh..wh..opq", b""), ("old/b", b"b")])
        settings = {"Entrypoint": ["/bin/try"], "Cmd": ["about"], "Env": ["PATH=/bin", "FROM_IMAGE=yes"], "WorkingDir": "/srv"}
        Registry.image("try:latest", [base, top], settings)
        Registry.image("damaged:latest", [base, layer([("etc/note", b"third")])], settings, damage=True)
        big = layer([("bin", None), ("bin/try", code), ("noise", os.urandom(1 << 20))])
        Registry.image("big:latest", [big], settings)
        blob = "sha256:" + hashlib.sha256(big).hexdigest()
        for name in "basic", "bearer", "public":
            Registry.image(name + ":latest", [base], settings)
        # Its links must lead into the image, not to the files of the system.
        Registry.image("evil:latest", [base, layer([("etc2", ("link", "/etc")), ("etc2/planted", b"planted"), ("../../../../etc/climbed", b"x")])], settings)
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Registry)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        at = "http://10.0.2.2:%d/" % server.server_port

        port, closed = free_port(), free_port()
        cmd = smoke.qemu_cmd(args)
        i = next(i for i, a in enumerate(cmd) if a.startswith("user,"))
        cmd[i] += ",hostfwd=tcp:127.0.0.1:%d-:8080,hostfwd=tcp:127.0.0.1:%d-:80" % (port, closed)
        def boot(log):
            s = smoke.Serial(cmd, log)
            try:
                s.expect(b"Root filesystem: ext2", args.boot_timeout, "the ext2 root to mount")
                s.expect(b"headless console", args.boot_timeout, "the headless console")
                s.expect(smoke.PROMPT, 30, "the shell prompt")
            except BaseException:
                s.close()
                raise
            return s

        s = boot(args.log)
        try:
            def run(line, *outputs, without=(), timeout=30):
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

            def fetch():
                """What the container says to this machine; it may still be starting."""
                end = time.monotonic() + 15
                while True:
                    try:
                        with urllib.request.urlopen("http://127.0.0.1:%d/" % port, timeout=5) as r:
                            return r.read()
                    except OSError as e:
                        if time.monotonic() > end:
                            raise smoke.Failure("no answer from the container: %s" % e)
                        time.sleep(.3)

            step = lambda t: print("oci: " + t, flush=True)
            step("getting images")
            run("echo of the system > /etc/outside")
            run("oci pull %stry" % at, "Done.")
            run("oci pull %sdamaged" % at, "oci: ", without=("Done.",))
            run("oci pull %snowhere" % at, "oci: ")
            run("oci images", "try", without=("damaged", "nowhere"))
            step("downloads that break off or stall")
            def pull(where, *todo, text=(), asked=None, timeout=60):
                Registry.trouble, Registry.asked = (where, list(todo)), []
                begun = time.monotonic()
                run("oci pull %sbig" % at, *text, timeout=timeout)
                print("oci:   %s: %.0f s, asked for %s" % (" ".join(todo), time.monotonic() - begun, Registry.asked), flush=True)
                if asked and not asked(Registry.asked):
                    raise smoke.Failure("%s: asked for %s" % (todo, Registry.asked))
                run("oci rmi %sbig" % at)
            resumed = lambda a: len(a) == 2 and a[0] is None and a[1]
            half = "bytes=%d-" % (len(big) // 2)
            pull(blob, "cut", text=("trying again", "Done."), asked=lambda a: a == [None, half])
            pull(blob, "silent", text=("trying again", "Done."), asked=lambda a: a == [None, half])
            pull(blob, "trickle", text=("trying again", "Done."), asked=resumed)
            pull(blob, "cut", "deaf", text=("trying again", "Done."))  # does not know `Range`: all of it again
            pull(blob, "mute", "busy", text=("trying again", "trying again", "Done."))
            pull("big/manifests", "mute", text=("Done.",))
            pull("big/manifests", "silent", text=("Done.",))
            Registry.trouble = (blob, ["busy"] * 9)
            run("oci pull %sbig" % at, "answered with error 503", without=("Done.",))
            if len(Registry.trouble[1]) != 5:
                raise smoke.Failure("it asked %d times" % (9 - len(Registry.trouble[1])))
            Registry.trouble = ("", [])
            step("private images")
            run("oci pull %spublic" % at, "Done.")
            run("oci pull %sbasic" % at, "oci login", without=("Done.",))
            run("oci pull %sbearer" % at, "oci login", without=("Done.",))
            for Registry.basic in True, False:
                run("oci login %s -u tester -p wrong" % at, "does not accept")
                run("echo right:one | oci login %s -u tester --password-stdin" % at, "accepts tester")
            run("oci pull %sbasic" % at, "Done.")
            run("oci pull %sbearer" % at, "Done.")
            run("oci logout %s" % at)
            run("oci pull %sbearer" % at, "oci login", without=("Done.",))
            run("oci run --rm %sevil show /etc/planted" % at)
            run("ls /etc", without=("planted", "climbed"))

            step("settings of the image and of the command")
            run("oci run --rm -e MINE=1 --name one %stry" % at, "dir /srv user 0:0 host one FROM_IMAGE=yes MINE=1")
            run("oci run --rm -w /etc -u 7:8 %stry about" % at, "dir /etc user 7:8")
            run("oci run --rm %stry exit 7" % at)
            run("echo $?", "7")
            run("oci run --rm %stry show /etc/note /etc/abs /etc/gone /old/a /old/b" % at, "/etc/note: second", "/etc/abs: second",
                "/etc/gone: No such file", "/old/a: No such file", "/old/b: b")

            step("apart from the system and from each other")
            run("oci run --rm %stry escape" % at, "escape done", without=("of the system", "sees process"))
            run("oci run --rm %stry write /etc/note changed" % at, "/etc/note: changed")
            run("oci run --rm %stry show /etc/note" % at, "/etc/note: second")
            run("mkdir /shared")
            run("oci run --rm -v /shared:/data %stry write /data/file kept" % at, "/data/file: kept")
            run("cat /shared/file", "kept")

            step("users and file permissions")
            run("oci run --rm %stry users" % at, "user 7: secret dark note tmp root refused, work allowed, tmp allowed.",
                "user 1000: secret dark note tmp root refused, work refused, tmp allowed.")
            run("oci run --rm -u 7 %stry write /etc/note mine" % at, "/etc/note: Permission denied")
            run("oci run --rm -u web %stry groups" % at, "groups of 70:71: 80 81.")
            run("oci run --rm -u 7:8 %stry groups" % at, "groups of 7:8:.")
            run("echo hidden > /shared/hidden")
            run("oci run --rm -v /shared:/data %stry mode /data/hidden 600" % at)
            run("cat /shared/hidden", "hidden")
            run("oci run --rm -u 7 -v /shared:/data %stry show /data/file /data/hidden" % at, "/data/file: kept", "/data/hidden: Permission denied")
            run("oci run --rm -u 7 -v /shared:/data %stry write /data/new x" % at, "/data/new: Permission denied")

            step("a server in the background")
            run("oci run -d --name web -p 8080:80 %stry serve" % at, "web runs in the background")
            if fetch() != b"from container":
                raise smoke.Failure("wrong answer from the container")
            run("wget -qO- http://127.0.0.1:8080", "from container")
            run("oci run --rm %stry get host 8080" % at, "host says from container")
            run("oci run --rm -u 7 %stry show /etc/note" % at, "/etc/note: second")
            results = []
            many = [threading.Thread(target=lambda: results.append(fetch())) for _ in range(12)]
            for t in many: t.start()
            for t in many: t.join()
            if results != [b"from container"] * 12:
                raise smoke.Failure("%d of 12 requests at once were answered" % results.count(b"from container"))
            run("oci ps", "running")
            run("oci run --rm %stry procs" % at, "1 program, mine 1, exe /bin/try, cwd /srv", "stack 1 link 1 threads 1 memory 1", "/dev/root / ext2", without=("reads of",))
            run("ps", "/bin/try serve")
            run("oci logs web", "serving port 80")
            run("oci exec web /bin/try show /etc/note", "/etc/note: second")
            run("oci run --rm -p 8080:81 %stry" % at, "used by another container")
            # A container keeps its files when the image goes.
            run("oci rmi %stry" % at, "try")
            run("oci exec web /bin/try show /etc/note", "/etc/note: second")
            start = time.monotonic()
            run("oci stop web", "web")
            if time.monotonic() - start > 5:
                raise smoke.Failure("the container did not end when asked")
            run("oci logs web", "asked to end")
            run("oci start web", "web")
            fetch()
            run("oci stop web", "web")

            step("containers and 127.0.0.1")
            run("oci run -d --name one %stry serve" % at)
            run("oci run -d --name two %stry serve 127.0.0.1" % at)  # the same port, for itself
            run("oci ps", "10.88.0.2", "10.88.0.3")
            run("oci run --rm --name three %stry get one 80" % at, "one says from container")
            run("oci logs one", "asked by 10.88.0.4")
            run("oci run --rm %stry get two 80" % at, "two: Connection refused")
            run("oci exec two /bin/try get 127.0.0.1 80", "127.0.0.1 says from container")
            run("oci logs two", "asked by 127.0.0.1")
            run("oci run --rm %stry get 127.0.0.1 80" % at, "127.0.0.1: Connection refused")
            run("oci run --rm %stry get nobody 80" % at, "nobody: ")
            try:
                with urllib.request.urlopen("http://127.0.0.1:%d/" % closed, timeout=3):
                    raise smoke.Failure("a port that is not published can be reached from outside")
            except OSError:
                pass
            run("echo 192.0.2.7 mine > /shared/hosts")
            run("oci run --rm -v /shared/hosts:/etc/hosts %stry show /etc/hosts" % at, "192.0.2.7 mine")
            run("cat /shared/hosts", "192.0.2.7 mine")
            s.send(b"\x03")  # Ctrl+C is not for what runs in the background
            time.sleep(.5)
            run("oci ps", "one", "running", "two", "running")
            run("oci stop one two", "one", "two")
            run("oci rm one two", "one", "two")

            step("limits of memory")
            run("oci run --rm -m 64m %stry eat 40" % at, "ate 40")
            run("oci run --rm -m 64m %stry eat 100" % at, without=("ate 100", "refused"))
            run("echo $?", "137")
            run("oci run --rm -m 64m %stry feed 40" % at, "child 0: signal 0", "child 1: signal 0")
            run("oci run --rm -m 64m %stry feed 80" % at, "child 0: signal 9", "child 1: signal 9")
            run("oci run --rm -m 64m %stry show /proc/meminfo" % at, "65536 kB")
            run("oci run --rm -m 5 %stry" % at, "is not a size")
            run("oci run -d --restart -m 32m --name greedy %stry eat 50 9" % at)
            run("oci run -d -m 64m --name modest %stry eat 20 99" % at)
            time.sleep(2)
            run("oci logs greedy", "status 137 (out of memory)")
            run("oci stats", "modest", "20.", "64.0M")
            run("oci stop greedy", "greedy")
            # Without a limit: the biggest has to go, and the system goes on.
            run("oci run --rm %stry eat 4000" % at, without=("ate 4000",), timeout=60)
            run("echo $?", "137")
            run("oci stats", "modest", "20.")
            run("oci stop modest", "modest")
            run("oci rm greedy modest", "greedy", "modest")

            step("ending and removing")
            run("oci run -d --name leaver %stry leave" % at)
            time.sleep(1)
            run("ps", "COMMAND", without=("try",))
            run("oci run -d --restart --name again %stry exit 3" % at)
            time.sleep(3)
            run("oci logs again", "ended with status 3; starting it again")
            run("oci stop again", "again")
            run("oci rm web leaver again", "web")
            run("oci ps", without=("web", "leaver", "again"))
            run("oci rmi %stry" % at, "try")
            run("oci images", without=("try",))
            run("cat /etc/outside", "of the system")

            step("starting with the system")
            run("oci run -d --restart --name always -p 8080:80 %stry serve" % at)
            run("oci run -d --restart --name later -p 8081:80 %stry serve" % at)
            run("oci run -d --restart --name never -p 8082:80 %stry serve" % at)
            run("oci run -d --name once -p 8083:80 %stry serve" % at)
            run("oci stop never", "never")
            run("oci stop --all", "always", without=("never",))
            run("oci start always", "always")  # so one is running when the power goes, and one is not
            time.sleep(1)
        finally:
            s.close()
        s = boot(args.log + ".2")
        try:
            if fetch() != b"from container":
                raise smoke.Failure("wrong answer after the start")
            time.sleep(2)
            run("cat /var/lib/oci/boot.log", "always started", "later started", without=("never", "once"))
            run("oci ps", "running", "running", without=("10.88.0.4",))
            run("oci stop --all", "always", "later")
            run("oci ps", without=("running, pid",))
            step("switching off")
            run("oci run -d --restart --name saver -v /shared:/data %stry save" % at)
            run("oci start always", "always")
            s.send(b"poweroff\r")
            s.expect(b"shutting down", 20, "the end of the system")
            s.proc.wait(10)
        finally:
            s.close()
        r = subprocess.run([tool("debugfs"), "-R", "cat /shared/saved", args.disk], capture_output=True, text=True)
        if r.stdout != "all of it":
            raise smoke.Failure("a container had no time to save when the system was switched off")
        r = subprocess.run([tool("e2fsck"), "-fn", args.disk], capture_output=True, text=True)
        if r.returncode:
            raise smoke.Failure("the disk is damaged:\n" + r.stdout)
    except smoke.Failure as e:
        print("oci: FAIL: %s (transcript in %s)" % (e, args.log), file=sys.stderr)
        return 1
    finally:
        if server:
            server.shutdown()
        shutil.rmtree(work)
    print("oci: PASS (transcript in %s)" % args.log)
    return 0


if __name__ == "__main__":
    sys.exit(main())
