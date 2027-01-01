#!/usr/bin/env python3
"""Boot smoke test for the headless (GUI=0) kernel.

Boots the ISO in QEMU with the serial port on stdio, then drives the userspace
shell over serial the way a user would and checks what comes back:

  1. boot brings up the NIC and gets a DHCP lease from QEMU's user-mode
     network, then reaches the shell prompt
  2. a command runs and its output is the *result*, not just the echo of the
     typed line (variable expansion tells the two apart)
  3. Ctrl+C interrupts a long-running program and the prompt returns
  4. `exit` makes the console respawn the shell

With --root-disk IMG it runs a persistence test instead: write files to the
ext2 root, cut the power, boot the same disk again and read them back. IMG must
be a fresh ext2 image; the test writes to it.

Any kernel panic or CPU exception banner fails the run immediately.  The full
serial transcript is written to the log file so a CI failure can be read
afterwards.

Usage: smoke-headless.py ISO [--log FILE] [--qemu BIN] [--nic MODEL] [--boot-timeout SECS]
                         [--root-disk IMG]
"""

import re
import argparse
import bisect
import os
import select
import socket
import subprocess
import sys
import tempfile
import time

PROMPT = b"$ "
FATAL = (b"KERNEL PANIC", b"CPU EXCEPTION", b"test: FAILED")


class Failure(Exception):
    pass


class Serial:
    """The QEMU process plus everything it has written so far."""

    def __init__(self, cmd, log_path):
        self.monitor = None
        if "-monitor" not in cmd:
            self.monitor = tempfile.mktemp(prefix="oxmon")
            cmd = cmd + ["-monitor", "unix:%s,server=on,wait=off" % self.monitor]
        self.proc = subprocess.Popen(
            cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, bufsize=0)
        self.buf = b""
        self.pos = 0  # everything before this has already been matched
        self.log = open(log_path, "wb")

    def where(self):
        """Where each core is in the kernel, twice, how it got there, and who has the
        kernel's lock: what to ask when nothing happens any more."""
        if not self.monitor or self.proc.poll() is not None:
            return ""
        kernel = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "kernel", "kernel")
        code, data = [], {}
        try:
            for line in subprocess.run(["nm", "-C", kernel], capture_output=True, text=True).stdout.splitlines():
                at, kind, name = line.split(" ", 2)
                if kind in "tT":
                    code.append((int(at, 16), name.replace("kernel::kernel::", "")))
                found = re.search(r"smp(?:::|\d+)(NEXT|CALLED|OWNER|WAITING|MORE|CORES)\b", name)
                if found:
                    data[found[1]] = int(at, 16)
        except (OSError, ValueError):
            pass
        code.sort()
        end = max((at for at, _ in code), default=0) + 0x1000

        def name(at):
            n = bisect.bisect(code, (at, "~")) - 1
            return "%s+%#x" % (code[n][1], at - code[n][0]) if n >= 0 and at < end else None

        said = []
        try:
            with socket.socket(socket.AF_UNIX) as s:
                s.connect(self.monitor)
                s.settimeout(5)

                def ask(line):
                    text = b""
                    s.sendall(line.encode() + b"\n")
                    while not text.endswith(b"(qemu) "):
                        text += s.recv(65536)
                    return text.decode(errors="replace").split("\n", 1)[-1]

                def words(at, count, size="g"):
                    lines = ask("x /%d%sx %#x" % (count, size, at)).splitlines()
                    return [int(w, 16) for l in lines if ": " in l for w in l.split(": ")[1].split() if w.startswith("0x")]

                while not s.recv(65536).endswith(b"(qemu) "):
                    pass
                for look in range(2):
                    for core, part in enumerate(re.split(r"CPU#\d+", ask("info registers -a"))[1:]):
                        at = re.search(r"RSP=([0-9a-f]+).*?RIP=([0-9a-f]+) RFL=([0-9a-f]+).*?HLT=(\d)", part, re.S)
                        if not at:
                            continue
                        rsp, rip, flags = (int(x, 16) for x in at.groups()[:3])
                        said.append("core %d: %#x %s%s%s" % (core, rip, name(rip) or "a program", ", waits" if at[4] == "1" else "", "" if flags & 0x200 else ", interrupts off"))
                        if look and name(rip):
                            ask("cpu %d" % core)
                            stack = words(rsp, 400)
                            said.append("    stack at %#x: %s" % (rsp, " ".join("%x" % w for w in stack[:48])))
                            calls = [name(w) for w in stack]
                            said.append("    called by: " + ", ".join([c for c in calls if c][:25]))
                for look in range(2):
                    if look:
                        time.sleep(5)
                    said.append("lock%s: " % (", 5 s later" if look else "") + ", ".join("%s %s" % (n, words(data[n], 1, "w")) for n in ("CALLED", "NEXT", "OWNER", "WAITING", "MORE") if n in data))
                for core in range(4 if "CORES" in data else 0):
                    said.append("core %d has: %s" % (core, " ".join("%x" % w for w in words(data["CORES"] + 0x180 * core, 48))))
        except (OSError, ValueError, IndexError) as e:
            said.append("QEMU's monitor: %r" % e)
        return "\n".join(said)

    def _read(self, deadline):
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return
        ready, _, _ = select.select([self.proc.stdout], [], [], min(remaining, 0.5))
        if not ready:
            return
        chunk = os.read(self.proc.stdout.fileno(), 4096)
        if not chunk:
            raise Failure("QEMU exited (code %s)" % self.proc.poll())
        self.buf += chunk
        self.log.write(chunk)
        self.log.flush()
        for marker in FATAL:
            if marker in self.buf:
                raise Failure("the transcript has %r" % marker.decode())

    def expect(self, needle, timeout, what):
        """Wait for `needle` after the last match; consume up to its end."""
        deadline = time.monotonic() + timeout
        while True:
            idx = self.buf.find(needle, self.pos)
            if idx >= 0:
                self.pos = idx + len(needle)
                return
            if time.monotonic() >= deadline:
                raise Failure("timed out after %ss waiting for %s (%r)\n%s"
                              % (timeout, what, needle.decode(errors="replace"), self.where()))
            self._read(deadline)

    def expect_echo(self, line, timeout):
        """Wait for a typed line to come back. The kernel's own messages may be in it."""
        message = rb"(?:scheduler|\[\w+\]|SYSCALL)[^\n]*\n"
        echo = re.compile(rb"(?:%s)?" % message + (rb"(?:%s)*" % message).join(re.escape(line[i:i + 1]) for i in range(len(line))))
        deadline = time.monotonic() + timeout
        while not (found := echo.search(self.buf, self.pos)):
            if time.monotonic() >= deadline:
                raise Failure("timed out after %ss waiting for the echo of the command (%r)\n%s"
                              % (timeout, line.decode(errors="replace"), self.where()))
            self._read(deadline)
        self.pos = found.end()

    def send(self, data):
        # Terminals send CR for Enter; the console translates it, so send what
        # a real terminal would rather than a bare LF.
        self.proc.stdin.write(data)
        self.proc.stdin.flush()

    def close(self):
        if self.proc.poll() is None:
            self.proc.kill()
            self.proc.wait()
        if self.monitor and os.path.exists(self.monitor):
            os.remove(self.monitor)
        self.log.close()


# How many processor cores the machine has, for all tests that start one.
CORES = os.environ.get("CORES", "4")


def qemu_cmd(args):
    cmd = [
        args.qemu,
        "-M", "pc", "-cpu", "max", "-m", "2G", "-smp", CORES,
        "-serial", "stdio", "-display", "none", "-no-reboot",
        "-cdrom", args.iso, "-boot", "d",
        # Pin the NIC so the DHCP check below tests a known driver.
        "-netdev", "user,id=net0", "-device", args.nic + ",netdev=net0",
    ]
    if args.root_disk:
        cmd += ["-drive", "file=%s,format=raw,if=ide,index=3" % args.root_disk]
    return cmd


def run_persistence(args):
    def boot(log):
        s = Serial(qemu_cmd(args), log)
        try:
            s.expect(b"Root filesystem: ext2", args.boot_timeout, "the ext2 root to mount")
            s.expect(b"headless console", args.boot_timeout, "the headless console banner")
            s.expect(PROMPT, 30, "the first shell prompt")
        except BaseException:
            s.close()
            raise
        return s

    def command(s, line, output=None):
        s.send(line + b"\r")
        s.expect(line, 10, "the shell echoing the command")
        if output:
            s.expect(output, 10, "the output of %r" % line.decode())
        s.expect(PROMPT, 10, "prompt after %r" % line.decode())

    step("first boot: write files")
    s = boot(args.log)
    try:
        # $W keeps the expected text out of the echoed command line.
        command(s, b"export W=survived")
        command(s, b"echo builtin-$W > /home/a.txt")
        command(s, b"echo appended-$W >> /home/a.txt")
        # A child process writing through an inherited descriptor.
        command(s, b"cat /home/a.txt > /home/b.txt")
        command(s, b"echo volatile-$W > /tmp/c.txt")
        s.send(b"disktest\r")
        s.expect(b"disktest: ALL OK", 60, "disktest to pass")
        s.expect(PROMPT, 10, "prompt after disktest")
        # It maps files and reads /etc/resolv.conf, which need the root disk.
        step("memory of large programs: vmtest passes")
        s.send(b"vmtest\r")
        s.expect(b"vmtest: ALL OK", 60, "vmtest to pass")
        s.expect(PROMPT, 10, "prompt after vmtest")
        time.sleep(4)  # what is older than two seconds must be there, without `sync`
    finally:
        s.close()  # kills QEMU: no clean shutdown

    step("second boot: read them back")
    s = boot(args.log + ".boot2.log")
    try:
        for path in (b"/home/a.txt", b"/home/b.txt"):
            command(s, b"cat " + path, b"builtin-survived\nappended-survived"
                    if b"\r\n" not in s.buf else b"builtin-survived\r\nappended-survived")
        command(s, b"cat /tmp/c.txt", b"not found")
        command(s, b"disktest check", b"disktest: ALL OK")
    finally:
        s.close()


def run(args):
    s = Serial(qemu_cmd(args), args.log)
    try:
        step("boot: NIC up and DHCP lease (%s)" % args.nic)
        # A lease proves frames go out and come back through the driver's DMA
        # rings; the static fallback would print "DHCP timeout" instead.
        s.expect(b"[net] DHCP lease", args.boot_timeout, "a DHCP lease")

        step("boot to shell prompt")
        s.expect(b"headless console", args.boot_timeout, "the headless console banner")
        s.expect(PROMPT, 30, "the first shell prompt")

        step("run a command")
        s.send(b"export SMOKE=passed\r")
        s.expect(PROMPT, 10, "prompt after export")
        # The shell echoes the typed line, which contains "$SMOKE"; only the
        # command's real output contains the expanded "smoke-passed".
        s.send(b"echo smoke-$SMOKE\r")
        s.expect(b"smoke-passed", 10, "the expanded echo output")
        s.expect(PROMPT, 10, "prompt after echo")

        step("Ctrl+C interrupts a running program")
        s.send(b"sleep 60\r")
        s.expect(b"sleep 60", 10, "the shell echoing the sleep command")
        time.sleep(2)  # let the child start before interrupting it
        s.send(b"\x03")
        # sleep would hold the prompt for 60s; getting it back quickly means
        # the SIGINT reached the child.
        s.expect(PROMPT, 15, "prompt after Ctrl+C")

        step("shared libraries: sharedtest passes")
        s.send(b"sharedtest\r")
        s.expect(b"sharedtest: ALL OK", 60, "sharedtest to pass")
        s.expect(PROMPT, 10, "prompt after sharedtest")

        step("sockets, epoll, shared memory: ipctest passes")
        s.send(b"ipctest\r")
        s.expect(b"ipctest: ALL OK", 60, "ipctest to pass")
        s.expect(PROMPT, 10, "prompt after ipctest")

        step("signals: signaltest passes")
        s.send(b"signaltest\r")
        s.expect(b"signaltest: ALL OK", 60, "signaltest to pass")
        s.expect(PROMPT, 10, "prompt after signaltest")

        step("network inside this machine: nettest passes")
        s.send(b"nettest\r")
        s.expect(b"nettest: ALL OK", 60, "nettest to pass")
        s.expect(PROMPT, 10, "prompt after nettest")

        step("pseudo-terminals, sh -c, sh in a terminal: ptytest passes")
        s.send(b"ptytest\r")
        s.expect(b"ptytest: ALL OK", 60, "ptytest to pass")
        s.expect(PROMPT, 10, "prompt after ptytest")

        step("threads: threadtest passes, Ctrl+C ends a program with threads")
        s.send(b"threadtest\r")
        s.expect(b"threadtest: ALL OK", 60, "threadtest to pass")
        s.expect(PROMPT, 10, "prompt after threadtest")
        step("several cores: coretest passes")
        s.send(b"coretest\r")
        s.expect(b"coretest: ALL OK", 60, "coretest to pass")
        s.expect(PROMPT, 10, "prompt after coretest")
        s.send(b"threadtest spin\r")
        s.expect(b"threadtest spin", 10, "the shell echoing the command")
        time.sleep(1)
        s.send(b"\x03")
        s.expect(PROMPT, 15, "prompt after Ctrl+C with threads")

        step("terminal: a program waits for a key, Ctrl+C ends the wait")
        for key, output in ((b"k\r", b"disktest: ALL OK"), (b"\x03", None)):
            s.send(b"disktest tty\r")
            s.expect(b"through a copy", 10, "output through a copy of stdout")
            s.expect(b"press k", 10, "disktest asking for a key")
            time.sleep(1)  # it must wait, not give up
            s.send(key)
            if output:
                s.expect(output, 10, "disktest to get the key")
            s.expect(PROMPT, 10, "prompt after disktest")

        step("Ctrl+Z stops a program, fg and bg let it go on")
        s.send(b"sleep 300\r")
        time.sleep(1)
        s.send(b"\x1a")
        s.expect(b"Stopped  sleep 300", 10, "the shell saying that it stopped")
        s.expect(PROMPT, 10, "prompt after Ctrl+Z")
        s.send(b"bg\r")
        s.expect(b"Running  sleep 300", 10, "the shell letting it go on")
        s.expect(PROMPT, 10, "prompt after bg")
        s.send(b"\x03")  # not for what is in the background
        s.send(b"jobs\r")
        s.expect(b"Running  sleep 300", 10, "the list of jobs")
        s.expect(PROMPT, 10, "prompt after jobs")
        s.send(b"fg\r")
        time.sleep(1)
        s.send(b"\x03")
        s.expect(PROMPT, 10, "prompt after Ctrl+C")

        step("ps lists all programs, with their arguments")
        s.send(b"sleep 47 &\r")
        s.expect(PROMPT, 10, "prompt after starting a program in the background")
        s.send(b"ps\r")
        s.expect(b"COMMAND", 10, "the heading of ps")
        s.expect(b"K sleep 47", 10, "the sleeping program")
        s.expect(b"K ps", 10, "ps itself")
        s.expect(PROMPT, 10, "prompt after ps")
        s.send(b"cat /proc/self/cmdline /proc/loadavg /proc/self/status\r")
        s.expect(b"cat\x00/proc/self/cmdline\x00", 10, "the arguments of a program")
        s.expect(b"/3 ", 10, "the load, with three programs")
        s.expect(b"State:\tR (running)", 10, "the state of a program")
        s.expect(PROMPT, 10, "prompt after cat")

        step("exit respawns the shell")
        s.send(b"exit\r")
        s.expect(b"shell exited", 10, "the console noticing the shell exit")
        s.expect(PROMPT, 30, "the respawned shell's prompt")
    finally:
        s.close()


def step(name):
    print("smoke: " + name, flush=True)


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("iso")
    p.add_argument("--log", default="smoke-headless.log")
    p.add_argument("--qemu", default="qemu-system-x86_64")
    p.add_argument("--nic", default="e1000",
                   help="QEMU NIC model: e1000, rtl8139 or pcnet")
    p.add_argument("--boot-timeout", type=float, default=180,
                   help="seconds to reach the console (TCG in CI is slow)")
    p.add_argument("--root-disk", metavar="IMG",
                   help="run the persistence test on this fresh ext2 image")
    args = p.parse_args()

    start = time.monotonic()
    try:
        (run_persistence if args.root_disk else run)(args)
    except Failure as e:
        print("smoke: FAIL: %s" % e, file=sys.stderr)
        print("smoke: serial transcript in %s" % args.log, file=sys.stderr)
        try:
            with open(args.log, "rb") as f:
                tail = f.read()[-3000:]
            sys.stderr.write("---- last serial output ----\n")
            sys.stderr.write(tail.decode(errors="replace") + "\n")
        except OSError:
            pass
        return 1
    print("smoke: PASS in %.1fs (transcript in %s)" % (time.monotonic() - start, args.log))
    return 0


if __name__ == "__main__":
    sys.exit(main())
