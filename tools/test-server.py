#!/usr/bin/env python3
"""Test of the server image, in QEMU with a stand-in for EC2's metadata service.

Boots the image from an NVMe disk; the SSH key and the user data come from the
service, and the user data starts nginx. Then logs in over SSH, starts Redis and
PostgreSQL, presses the power button as "Stop instance" does, boots again, and looks
whether all of it is back. Then boots the disk as another instance, and checks it
with e2fsck. The image itself is not changed. EC2's network card is not tested
here, as QEMU has none; see `make -C kernel test-ena`.

Needs the internet, ssh, and e2fsprogs. To make the image: make server

Usage: test-server.py [IMAGE] [--uefi FIRMWARE] [--log FILE] [--e2fsprogs DIR]
"""
import argparse, os, re, shlex, shutil, socket, subprocess, sys, tempfile, time, urllib.request

ROOT = 133120 * 512  # where the root filesystem begins, as in the Makefile


def metadata(folder):
    """Answer one request on stdin, from the files in `folder`. Version 2 only."""
    head = b""
    while b"\r\n\r\n" not in head:
        part = os.read(0, 4096)
        if not part:
            return
        head += part
    line, *rest = head.decode().split("\r\n")
    method, path, _ = line.split(" ")
    headers = {k.lower(): v.strip() for k, v in (h.split(":", 1) for h in rest if ":" in h)}
    status, body = "404 Not Found", b"none"
    file = os.path.join(folder, path.replace("/latest/", "").replace("/", "_"))
    if path == "/latest/api/token":
        good = method == "PUT" and int(headers.get("x-aws-ec2-metadata-token-ttl-seconds", 0)) > 0
        status, body = ("200 OK", b"TOKEN==") if good else ("400 Bad Request", b"")
    elif headers.get("x-aws-ec2-metadata-token") != "TOKEN==":
        status = "401 Unauthorized"
    elif os.path.exists(file):
        with open(file, "rb") as f:
            status, body = "200 OK", f.read()
    os.write(1, b"HTTP/1.1 %s\r\nContent-Length: %d\r\nConnection: close\r\n\r\n%s" % (status.encode(), len(body), body))


class Failure(Exception):
    pass


def step(text):
    print("server: " + text, flush=True)


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Machine:
    def __init__(self, work, disk, args):
        self.work, self.log = work, args.log
        self.ssh_port, self.web_port = free_port(), free_port()
        self.start = os.path.getsize(self.log)
        service = " ".join(shlex.quote(a) for a in [sys.executable, os.path.abspath(__file__), "--metadata", os.path.join(work, "metadata")])
        # The service's address must be in the network, so the network is made around it.
        net = "user,id=net0,net=169.254.169.0/24,guestfwd=tcp:169.254.169.254:80-cmd:%s" % service.replace(",", ",,")
        for port, inside in (self.ssh_port, 22), (self.web_port, 80):
            net += ",hostfwd=tcp:127.0.0.1:%d-:%d" % (port, inside)
        firmware = ["-drive", "if=pflash,format=raw,readonly=on,file=" + args.uefi] if args.uefi else []
        self.monitor = os.path.join(work, "monitor")
        self.out = open(self.log, "ab")
        self.proc = subprocess.Popen(
            [args.qemu, "-M", "pc", "-cpu", "max", "-m", "2G", "-smp", os.environ.get("CORES", "4"), "-display", "none", "-serial", "stdio", "-no-reboot",
             "-monitor", "unix:%s,server,nowait" % self.monitor, "-drive", "if=none,id=root,format=qcow2,file=" + disk,
             "-device", "nvme,drive=root,serial=root,bootindex=1", "-netdev", net, "-device", "e1000,netdev=net0"] + firmware,
            stdin=subprocess.PIPE, stdout=self.out, stderr=self.out)

    def shown(self):
        with open(self.log, "rb") as f:
            f.seek(self.start)
            return f.read().decode(errors="replace")

    def expect(self, text, timeout):
        end = time.monotonic() + timeout
        while text not in self.shown():
            if self.proc.poll() is not None:
                raise Failure("QEMU ended while waiting for %r" % text)
            if time.monotonic() > end:
                raise Failure("no %r within %d s" % (text, timeout))
            time.sleep(0.3)

    def ssh(self, command, timeout=120, status=0):
        known = os.path.join(self.work, "known")
        r = subprocess.run(["ssh", "-F", "/dev/null", "-i", os.path.join(self.work, "key"), "-p", str(self.ssh_port), "-o", "IdentitiesOnly=yes",
                            "-o", "IdentityAgent=none", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=accept-new", "-o", "HostKeyAlias=server",
                            "-o", "UserKnownHostsFile=" + known, "-o", "LogLevel=ERROR", "-o", "ConnectTimeout=20", "oxide@127.0.0.1", command],
                           stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=timeout)
        if status is not None and r.returncode != status:
            raise Failure("%r: status %d, %r" % (command, r.returncode, r.stdout + r.stderr))
        return r.stdout

    def until(self, command, wanted, timeout=120):
        end = time.monotonic() + timeout
        while True:
            got = self.ssh(command, status=None)
            if wanted in got:
                return
            if time.monotonic() > end:
                raise Failure("%r never said %r but %r" % (command, wanted, got))
            time.sleep(2)

    def page(self, wanted, timeout=60):
        end = time.monotonic() + timeout
        while True:
            try:
                got = urllib.request.urlopen("http://127.0.0.1:%d/" % self.web_port, timeout=10).read().decode()
            except OSError as e:
                got = str(e)
            if wanted in got:
                return
            if time.monotonic() > end:
                raise Failure("the website says %r" % got[:200])
            time.sleep(1)

    def press_power(self):
        with socket.socket(socket.AF_UNIX) as s:
            s.connect(self.monitor)
            s.sendall(b"system_powerdown\n")
            begun = time.monotonic()
            try:
                self.proc.wait(60)
            except subprocess.TimeoutExpired:
                raise Failure("still on 60 s after the power button")
        return time.monotonic() - begun

    def close(self):
        self.proc.kill()
        self.proc.wait()
        self.out.close()


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("image", nargs="?", default="oxide_os-server.img")
    p.add_argument("--uefi", help="boot with this firmware, as edk2-x86_64-code.fd of QEMU, and not with BIOS")
    p.add_argument("--log", default="test-server.log")
    p.add_argument("--qemu", default="qemu-system-x86_64")
    p.add_argument("--e2fsprogs", default="/opt/homebrew/opt/e2fsprogs/sbin")
    args = p.parse_args()
    e2fsck = shutil.which("e2fsck", path=args.e2fsprogs + os.pathsep + os.environ["PATH"] + ":/usr/sbin:/sbin")
    if not e2fsck:
        sys.exit("e2fsck not found: install e2fsprogs")

    open(args.log, "wb").close()
    machine = None
    with tempfile.TemporaryDirectory() as work:
        try:
            info = os.path.join(work, "metadata")
            os.mkdir(info)

            def tell(what, text):
                with open(os.path.join(info, what), "w") as f:
                    f.write(text)

            subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "test", "-f", os.path.join(work, "key")], check=True)
            with open(os.path.join(work, "key.pub")) as f:
                tell("meta-data_public-keys_0_openssh-key", f.read())
            tell("meta-data_instance-id", "i-0000000000000001")
            tell("user-data", "#!/bin/sh\n# A comment; what follows is one line\noci run -d --name web --restart \\\n  -p 80:80 nginx:alpine\necho first > /from-user-data\n")
            disk = os.path.join(work, "disk.qcow2")
            subprocess.run(["qemu-img", "create", "-q", "-f", "qcow2", "-F", "raw", "-b", os.path.abspath(args.image), disk, "20G"], check=True)  # as a larger EBS volume

            step("first boot: SSH and nginx, as the metadata service says")
            begun = time.monotonic()
            machine = Machine(work, disk, args)
            machine.expect("cloud: instance i-0000000000000001, for the first time", 60)
            machine.expect("cloud: SSH is ready", 180)
            step("SSH after %d s" % (time.monotonic() - begun))
            machine.expect("cloud: the user data is done", 300)
            machine.page("Welcome to nginx")
            step("website after %d s" % (time.monotonic() - begun))
            if machine.ssh("cat /from-user-data") != "first\n":
                raise Failure("the user data did not run to its end")

            step("the filesystem has grown with the disk")
            if "ext2: the disk is larger now; growing" not in machine.shown() or "[nvme] disk0: 20480 MB, OxideOS" not in machine.shown():
                raise Failure("it did not grow")

            step("a container does not get to the metadata service, but to the internet")
            got = machine.ssh("oci exec web curl -s -m 5 -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' http://169.254.169.254/latest/api/token", status=None)
            if "TOKEN" in got:
                raise Failure("it got a token")
            machine.ssh("oci exec web curl -sf -m 30 -o /dev/null http://example.com/")

            step("Redis and PostgreSQL")
            machine.ssh("oci run -d --name cache --restart redis:alpine", 300)
            machine.ssh("oci run -d --name db --restart -e POSTGRES_PASSWORD=test -v /data/db:/var/lib/postgresql/data postgres:16-alpine", 600)
            machine.until("oci exec cache redis-cli set greeting hello", "OK")
            machine.until("oci logs db", "PostgreSQL init process complete", 300)
            machine.until("oci exec db psql -h 127.0.0.1 -U postgres -c 'create table t as select 42 as answer'", "SELECT 1")

            step("the power button")
            step("off after %.1f s" % machine.press_power())
            machine.close()

            step("second boot: everything is back")
            machine = Machine(work, disk, args)
            machine.expect("cloud: SSH is ready", 60)
            if "for the first time" in machine.shown() or "running the user data" in machine.shown():
                raise Failure("it was set up a second time")
            machine.page("Welcome to nginx")  # with the known host key, or ssh fails below
            machine.until("oci exec db psql -h 127.0.0.1 -U postgres -tc 'select answer from t'", "42")
            machine.until("oci exec cache redis-cli get greeting", "hello")
            print(machine.ssh("oci stats").rstrip())
            machine.press_power()
            machine.close()

            step("as another instance: a new host key, and its own user data")
            tell("meta-data_instance-id", "i-0000000000000002")
            subprocess.run(["qemu-img", "resize", "-q", disk, "40G"], check=True)
            tell("user-data", "#!/bin/sh\necho second > /from-user-data\n")
            with open(os.path.join(work, "known")) as f:
                old = f.read()
            os.rename(os.path.join(work, "known"), os.path.join(work, "known-before"))
            machine = Machine(work, disk, args)
            machine.expect("cloud: the user data is done", 60)
            if machine.ssh("cat /from-user-data") != "second\n":
                raise Failure("the new user data did not run")
            with open(os.path.join(work, "known")) as f:
                if f.read() == old:
                    raise Failure("two instances have the same host key")
            machine.press_power()
            text = open(args.log, errors="replace").read()
            bad = re.search(r".*(PANIC|EXCEPTION|\[timer\] ✗).*", text)
            if bad:
                raise Failure(bad.group(0))

            step("the filesystem")
            raw = os.path.join(work, "disk.raw")
            subprocess.run(["qemu-img", "convert", "-O", "raw", disk, raw], check=True)
            r = subprocess.run([e2fsck, "-fn", "%s?offset=%d" % (raw, ROOT)], capture_output=True, text=True)
            if r.returncode != 0:
                raise Failure("e2fsck: " + r.stdout[-2000:] + r.stderr)
        except (Failure, subprocess.TimeoutExpired) as e:
            print("server: FAIL: %s (transcript in %s)" % (e, args.log), file=sys.stderr)
            return 1
        finally:
            if machine:
                machine.close()
    print("server: PASS (transcript in %s)" % args.log)
    return 0


if __name__ == "__main__":
    if sys.argv[1:2] == ["--metadata"]:
        metadata(sys.argv[2])
    else:
        sys.exit(main())
