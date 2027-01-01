#!/usr/bin/env python3
"""Test of logging in to OxideOS over SSH, with a key.

Installs Alpine's dropbear with `pkg` (this needs the internet) in the headless
kernel, starts it, and logs in from this machine with `ssh`: commands and their
exit status, input and output, and an interactive shell with Ctrl+C. The key is
made for the test and only in the image. Then Alice gets an account, and logs in with a
password and with a key of her own; what is not hers must be refused. In the end Linux's
own `sudo` runs, which needs the setuid bit: for the owner, and not for Alice.

Needs ssh, ssh-keygen and e2fsprogs. To make a fresh image: make smoke-root.img

Usage: test-ssh.py ISO FRESH_EXT2_IMAGE [--log FILE] [--e2fsprogs DIR]
"""
import argparse, importlib.util, os, select, shutil, socket, subprocess, sys, tempfile, time

spec = importlib.util.spec_from_file_location("smoke", os.path.join(os.path.dirname(os.path.abspath(__file__)), "smoke-headless.py"))
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)


def step(text):
    print("ssh: " + text, flush=True)


class Terminal:
    """`ssh -tt`, and what it showed."""

    def __init__(self, cmd):
        self.proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, bufsize=0)
        self.buf = b""

    def expect(self, text, timeout=15):
        """What was shown up to and with `text`."""
        end = time.monotonic() + timeout
        while text not in self.buf:
            ready, _, _ = select.select([self.proc.stdout], [], [], max(0, end - time.monotonic()))
            chunk = os.read(self.proc.stdout.fileno(), 4096) if ready else b""
            if not chunk:
                raise smoke.Failure("the terminal did not show %r but %r" % (text, self.buf))
            self.buf += chunk
        at = self.buf.index(text) + len(text)
        shown, self.buf = self.buf[:at], self.buf[at:]
        return shown

    def type(self, data):
        self.proc.stdin.write(data)


def check(what, got, wanted):
    if got != wanted:
        raise smoke.Failure("%s: got %r, not %r" % (what, got, wanted))


def logins(ssh):
    def run(command, status=0, output=b"", **more):
        r = subprocess.run(ssh + [command], stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=30, **more)
        check("status of %r (stderr %r)" % (command, r.stderr), r.returncode, status)
        if output is not None:
            check("output of %r" % command, r.stdout, output)
        return r

    none = {"stdin": subprocess.DEVNULL}
    step("commands and their exit status")
    run("echo hi", output=b"hi\n", **none)
    run("exit 3", 3, **none)
    run("no-such-program", 127, **none)
    run("ptytest status 7", 7, **none)
    run("echo one two | wc -w", output=None, **none)

    step("input and output, 300 KB each way")
    data = bytes(i * 7 % 251 for i in range(300_000))
    run("ptytest copy", output=data, input=data)

    step("an interactive shell")
    t = Terminal(ssh + ["-tt"])
    try:
        t.expect(b"$ ", 30)
        t.type(b"echo status-$?\r")
        t.expect(b"\nstatus-0\r\n")
        t.expect(b"$ ")
        t.type(b"sleep 60\r")
        t.expect(b"sleep 60\r\n")
        time.sleep(1)
        t.type(b"\x03")
        t.expect(b"$ ", 5)
        t.type(b"ls /dev/pts\r")
        t.expect(b"0")
        t.expect(b"$ ")

        step("another login next to it")
        run("echo second", output=b"second\n", **none)
        t.type(b"exit 5\r")
        check("status of the shell", t.proc.wait(15), 5)
    finally:
        t.proc.kill()

    step("closing the connection ends what runs there")
    t = Terminal(ssh + ["-tt"])
    try:
        t.expect(b"$ ", 30)
        t.type(b"sleep 61\r")
        t.expect(b"sleep 61\r\n")
        time.sleep(1)
    finally:
        t.proc.kill()
    time.sleep(2)
    listing = run("ps", output=None, **none).stdout
    if b"sleep" in listing or b"ps" not in listing:
        raise smoke.Failure("still there: %r" % listing)


def others(ssh, by_password, key, console):
    """Alice logs in, as somebody who is not the computer's owner."""
    def run(how, command, status=0, output=None, user="alice"):
        r = subprocess.run(how(user) + [command], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=60)
        check("status of %r (%r)" % (command, r.stdout + r.stderr), r.returncode, status)
        if output is not None and output not in r.stdout:
            raise smoke.Failure("output of %r: %r, not %r" % (command, r.stdout, output))
        return r

    step("Alice logs in with her password")
    password = by_password("rabbit hole")
    run(password, "whoami; pwd", output=b"alice\n/home/alice")
    run(by_password("wrong"), "true", 255)
    with open(key + ".pub") as f:
        line = f.read().strip()
    run(password, "mkdir .ssh && echo '%s' > .ssh/authorized_keys" % line)
    step("and with a key")
    mine = lambda user: ssh(key, user)
    run(mine, "echo $USER in $HOME", output=b"alice in /home/alice")
    run(mine, "true", 255, user="oxide")
    run(mine, "true", 255, user="root")
    step("what is not hers is refused")
    for command in ("cat /etc/shadow", "cat /home/bob/letter", "touch /etc/new", "hostname wonderland", "kill 1"):
        r = subprocess.run(mine("alice") + [command], stdin=subprocess.DEVNULL, capture_output=True, timeout=60)
        if not r.returncode or b"$6$" in r.stdout or b"secret" in r.stdout:
            raise smoke.Failure("%r was not refused: %r" % (command, r.stdout + r.stderr))
    t = Terminal(mine("alice") + ["-tt"])
    try:
        t.expect(b"$ ", 30)
        t.type(b"echo in-$USER > /dev/tty\r")
        t.expect(b"\nin-alice\r\n")
        t.type(b"exit\r")
        check("status of the shell", t.proc.wait(15), 0)
    finally:
        t.proc.kill()

    step("sudo")
    console(b"pkg install sudo", b"Done.", 180)
    # It only heeds rules that are root's.
    console(b"su root -c \"echo 'oxide ALL=(ALL:ALL) NOPASSWD: ALL' > /etc/sudoers.d/oxide\"", None, 10)
    owner = lambda user: ssh(os.path.join(os.path.dirname(key), "key"), user)
    run(owner, "sudo -n /opt/look", output=b"Uid:\t0\t0\t0", user="oxide")
    run(mine, "sudo -n /opt/look", 1)


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("iso")
    p.add_argument("disk")
    p.add_argument("--log", default="test-ssh.log")
    p.add_argument("--qemu", default="qemu-system-x86_64")
    p.add_argument("--nic", default="e1000")
    p.add_argument("--boot-timeout", type=float, default=180)
    p.add_argument("--e2fsprogs", default="/opt/homebrew/opt/e2fsprogs/sbin")
    args = p.parse_args()
    args.root_disk = args.disk
    debugfs = shutil.which("debugfs", path=args.e2fsprogs + os.pathsep + os.environ["PATH"] + ":/usr/sbin:/sbin")
    if not debugfs:
        sys.exit("debugfs not found: install e2fsprogs")

    work = tempfile.mkdtemp()
    s = None
    try:
        key = os.path.join(work, "key")
        for name in (key, key + "-unknown", key + "-alice"):
            subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "test", "-f", name], check=True)
        # sudo looks for a file, which OxideOS's own commands are not.
        script = os.path.join(work, "look")
        with open(script, "w") as f:
            f.write("#!/bin/sh\ncat /proc/self/status\ncat /etc/shadow\n")
        os.chmod(script, 0o755)
        commands = "mkdir /.ssh\nwrite %s.pub /.ssh/authorized_keys\nmkdir /opt\nwrite %s /opt/look\n" % (key, script)
        subprocess.run([debugfs, "-w", "-f", "-", args.disk], input=commands.encode(), check=True, capture_output=True)

        with socket.socket() as free:
            free.bind(("127.0.0.1", 0))
            port = free.getsockname()[1]
        cmd = smoke.qemu_cmd(args)
        cmd[cmd.index("user,id=net0")] += ",hostfwd=tcp:127.0.0.1:%d-:22" % port
        s = smoke.Serial(cmd, args.log)
        s.expect(b"Root filesystem: ext2", args.boot_timeout, "the ext2 root to mount")
        s.expect(b"headless console", args.boot_timeout, "the headless console")
        s.expect(smoke.PROMPT, 30, "the shell prompt")

        def console(line, output, timeout):
            s.send(line + b"\r")
            s.expect(line, 10, "the echo of the command")
            if output:
                s.expect(output, timeout, "the output of %r" % line)
            s.expect(smoke.PROMPT, timeout, "the prompt after %r" % line)

        step("installing dropbear")
        console(b"pkg update", b"signature verified", 120)
        console(b"pkg install dropbear", b"Done.", 120)
        step("accounts for Alice and Bob")
        for user, full, secret in ((b"", b"", b"owner-1"), (b"alice", b" Alice Example", b"rabbit hole"), (b"bob", b"", b"builder")):
            s.send((b"adduser " + user + full if user else b"passwd") + b"\r")
            for question in (b"New password: ", b"again: "):
                s.expect(question, 20, "the question for a password")
                s.send(secret + b"\r")
            s.expect(smoke.PROMPT, 20, "the prompt")
        console(b'su bob -c "echo secret > /home/bob/letter"', None, 20)
        console(b'su root -c "dropbear -R -w"', None, 30)

        def ssh(key, user="oxide"):
            return ["ssh", "-F", "/dev/null", "-i", key, "-p", str(port), "-o", "IdentitiesOnly=yes", "-o", "IdentityAgent=none",
                    "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=" + os.path.join(work, "known"),
                    "-o", "LogLevel=ERROR", "-o", "ConnectTimeout=20", user + "@127.0.0.1"]

        def by_password(password):
            tell = os.path.join(work, "tell-" + password.split()[0])
            with open(tell, "w") as f:
                f.write("#!/bin/sh\necho '%s'\n" % password)
            os.chmod(tell, 0o700)
            return lambda user: ["env", "SSH_ASKPASS=" + tell, "SSH_ASKPASS_REQUIRE=force"] + [
                "BatchMode=no" if o == "BatchMode=yes" else o for o in ssh("/dev/null", user)[:-1]] + [
                "-o", "PreferredAuthentications=password", "-o", "NumberOfPasswordPrompts=1", user + "@127.0.0.1"]

        step("a key that is not in authorized_keys is refused")
        r = subprocess.run(ssh(key + "-unknown") + ["echo hi"], stdin=subprocess.DEVNULL, capture_output=True, timeout=60)
        if r.returncode != 255 or b"Permission denied" not in r.stderr:
            raise smoke.Failure("status %d, %r" % (r.returncode, r.stdout + r.stderr))
        logins(ssh(key))
        others(ssh, by_password, key + "-alice", console)
        s._read(time.monotonic() + 0.5)  # notices a panic
    except (smoke.Failure, subprocess.TimeoutExpired) as e:
        print("ssh: FAIL: %s (transcript in %s)" % (e, args.log), file=sys.stderr)
        return 1
    finally:
        if s:
            s.close()
        shutil.rmtree(work)
    print("ssh: PASS (transcript in %s)" % args.log)
    return 0


if __name__ == "__main__":
    sys.exit(main())
