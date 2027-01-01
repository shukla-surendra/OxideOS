#!/usr/bin/env python3
"""The installer, on an empty disk: does the new system start from it, and belong to the
person whose name was given? (x86-64, QEMU)

Installs with a name and a password, starts from that disk alone, logs in, and updates the
system from the ISO: the files must still be there. The same once more without a name:
then nobody is asked for a password.

Usage: test-install.py ISO [--log FILE]
"""
import argparse, concurrent.futures, importlib.util, os, subprocess, sys, tempfile

spec = importlib.util.spec_from_file_location("smoke", os.path.join(os.path.dirname(os.path.abspath(__file__)), "smoke-headless.py"))
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)
PATH = os.environ["PATH"] + ":/usr/sbin:/sbin:/opt/homebrew/opt/e2fsprogs/sbin:/usr/local/opt/e2fsprogs/sbin"
ROOT = 264192 * 512  # where the installer puts the third partition


class Machine:
    def __init__(self, disk, log, iso=None):
        cmd = ["qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1G", "-smp", "2", "-serial", "stdio", "-display", "none", "-no-reboot", "-net", "none"]
        cmd += ["-cdrom", iso, "-boot", "d", "-drive", "file=%s,format=raw,if=ide,index=3" % disk] if iso else ["-drive", "file=%s,format=raw,if=ide,index=0" % disk]
        self.s = smoke.Serial(cmd, log)

    def dialog(self, *steps):
        """Wait for a text, then type a line, and so on."""
        for text, answer in steps:
            self.s.expect(text.encode(), 60, text)
            if answer is not None:
                self.s.send(answer.encode() + b"\r")

    def run(self, line, text):
        self.s.send(line.encode() + b"\r")
        self.s.expect_echo(line.encode(), 20)
        self.s.expect(text.encode(), 20, "%r after %r" % (text, line))
        self.s.expect(smoke.PROMPT, 20, "the prompt")

    def off(self):
        self.s.send(b"poweroff\r")
        self.s.proc.wait(60)
        self.s.close()


def check_disk(disk, work):
    part = os.path.join(work, "root")
    with open(disk, "rb") as f, open(part, "wb") as to:
        f.seek(ROOT)
        to.write(f.read())
    tool = lambda *a: subprocess.run(a, env={**os.environ, "PATH": PATH}, capture_output=True, text=True)
    r = tool("e2fsck", "-fn", part)
    if r.returncode:
        raise smoke.Failure("the new file system has errors:\n" + r.stdout)
    return tool("debugfs", "-R", "stat /etc/oxide-setup", part).stdout


def installing(iso, log, named):
    say = lambda text: print("install%s: %s" % ("" if named else " without a name", text), flush=True)
    machines = []

    def machine(*a):
        machines.append(Machine(*a))
        return machines[-1]

    with tempfile.TemporaryDirectory(prefix="oxinst") as work:
        disk = os.path.join(work, "disk")
        with open(disk, "wb") as f:
            f.truncate(224 << 20)
        try:
            say("onto an empty disk")
            m = machine(disk, log + ".1", iso)
            m.dialog(("$ ", "install"), ("anything else to abort: ", "YES"))
            if named:
                m.dialog(("Name to log in with", "root"), ("full name", ""), ("Password", ""), ("Name of this computer", ""),
                         ("is taken", None), ("Name to log in with", "robin"), ("full name", "Robin Example"),
                         ("Password", " two words "), ("again: ", "two words"), ("not the same", None),
                         ("Password", " two words "), ("again: ", " two words "), ("Name of this computer", "nest"))
            else:
                m.dialog(("Name to log in with", ""))
            m.dialog(("Done!", None), ("$ ", "poweroff"))
            m.s.proc.wait(60)
            if b"two words" in bytes(m.s.buf):
                raise smoke.Failure("the installer showed the password")
            kept = check_disk(disk, work)
            if named and "Mode:  0600" not in kept or not named and "Inode:" in kept:
                raise smoke.Failure("what was asked for is not on the disk as it should be:\n" + kept)

            say("it starts from there")
            m = machine(disk, log + ".2")
            if named:
                m.dialog(("Name: ", "robin"), ("Password: ", "two words"), ("is not right", None), ("Name: ", "robin"), ("Password: ", " two words "), ("$ ", None))
                m.run("echo $USER in $HOME", "robin in /home/robin")
                m.run("hostname", "nest")
                m.run("cat /etc/passwd", "robin:x:1000:1000:Robin Example:/home/robin:")
            else:
                m.dialog(("headless console", None), ("$ ", None))
                m.run("echo $USER in $HOME", "oxide in /")
            m.run("echo a-letter > ~/letter", "")
            m.off()
            if "Inode:" in check_disk(disk, work):
                raise smoke.Failure("the file with the name and password is still there")

            say("an update keeps the files")
            m = machine(disk, log + ".3", iso)
            m.dialog(("$ ", "install"), ("UPDATE or YES", "UPDATE"), ("Done!", None), ("$ ", "poweroff"))
            m.s.proc.wait(60)
            m = machine(disk, log + ".4")
            m.dialog(("Name: ", "robin"), ("Password: ", " two words "), ("$ ", None)) if named else m.dialog(("headless console", None), ("$ ", None))
            m.run("cat ~/letter", "a-letter")
            m.off()
        finally:
            for m in machines:
                m.s.close()


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("iso")
    p.add_argument("--log", default="smoke-install.log")
    args = p.parse_args()
    with concurrent.futures.ThreadPoolExecutor() as pool:
        both = [pool.submit(installing, args.iso, args.log + end, named) for end, named in ((".named", True), (".plain", False))]
        for one in both:
            try:
                one.result()
            except (smoke.Failure, subprocess.TimeoutExpired) as e:
                print("install: FAIL: %s (serial output in %s.*)" % (e, args.log), file=sys.stderr)
                return 1
    print("install: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
