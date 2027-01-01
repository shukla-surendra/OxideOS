#!/usr/bin/env python3
"""Do accounts keep people apart? On the serial console, from a fresh disk.

Without a password there is a shell at once. Then the owner sets one and adds Alice and
Bob. Alice logs in, and must not get at what is Bob's or the system's, in any way that
she has: files, signals, su, switching off. All of it must still be so after a restart.
In the end the owner, Alice and the computer get other names, and keep what is theirs.

Usage: test-accounts.py ISO [--log FILE]
"""
import argparse, importlib.util, os, re, subprocess, sys, tempfile

spec = importlib.util.spec_from_file_location("smoke", os.path.join(os.path.dirname(os.path.abspath(__file__)), "smoke-headless.py"))
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)
PATH = os.environ["PATH"] + ":/usr/sbin:/sbin:/opt/homebrew/opt/e2fsprogs/sbin:/usr/local/opt/e2fsprogs/sbin"


class Console:
    def __init__(self, args, disk):
        self.s = smoke.Serial(smoke.qemu_cmd(args) + ["-drive", "file=%s,format=raw,if=ide,index=3" % disk], args.log)

    def wait(self, text, time=20):
        self.s.expect(text.encode(), time, text)

    def type(self, text):
        self.s.send(text.encode() + b"\r")

    def run(self, line):
        """Run one line in the shell. Returns what it wrote, and its exit status."""
        start = self.s.pos
        self.type(line)
        self.s.expect_echo(line.encode(), 20)
        self.wait(smoke.PROMPT.decode())
        self.type("echo status=$?")
        self.s.expect_echo(b"echo status=$?", 20)
        self.wait("status=")
        self.wait("\n")
        text = self.s.buf[start:self.s.pos].decode(errors="replace")
        self.wait(smoke.PROMPT.decode())
        return text, int(re.findall(r"status=(\d+)", text)[-1])

    def ok(self, line, text=""):
        out, status = self.run(line)
        if status or text not in out.split("\n", 1)[1]:
            raise smoke.Failure("%r: status %d, wanted %r in\n%s" % (line, status, text, out))
        print("ok    ", line)

    def refused(self, line, secret=None):
        out, status = self.run(line)
        if not status or secret and secret in out:
            raise smoke.Failure("%r was not refused:\n%s" % (line, out))
        print("ok    ", line, "(refused)")

    def ask(self, line, answers, end="$ "):
        """Run a program that asks."""
        self.type(line)
        for question, answer in answers:
            self.wait(question)
            self.type(answer)
        self.wait(end)
        print("ok    ", line)

    def log_in(self, name, password):
        self.wait("Name: ")
        self.type(name)
        self.wait("Password: ")
        self.type(password)
        self.wait(smoke.PROMPT.decode())
        print("ok     log in as", name)


def first(c):
    c.wait("Type 'help' for available commands", 240)
    c.wait("$ ")
    c.ok("echo $USER in $HOME", "oxide in /")
    c.ask("adduser alice", [("New password: ", "x1"), ("again: ", "x1")], "with a password of their own")
    c.wait("$ ")
    c.ask("passwd", [("New password: ", "owner-1"), ("again: ", "other")], "nothing was changed")
    c.wait("$ ")
    c.ask("passwd", [("New password: ", "owner-1"), ("again: ", "owner-1")], "is changed")
    c.wait("$ ")
    c.ask("adduser alice Alice Example", [("New password: ", "rabbit hole"), ("again: ", "rabbit hole")], "/home/alice")
    c.wait("$ ")
    c.ask("adduser bob", [("New password: ", "builder"), ("again: ", "builder")], "/home/bob")
    c.wait("$ ")
    c.ask("adduser bob", [("New password: ", "b"), ("again: ", "b")], "There is a user")
    c.wait("$ ")
    c.ask("adduser ../eve", [("New password: ", "b"), ("again: ", "b")], "not possible")
    c.wait("$ ")
    c.ok("su bob -c echo I am $USER", "I am")
    c.ok("su bob -c echo secret-words > /home/bob/letter")
    c.ok("cat /home/bob/letter", "secret-words")
    c.ok("cat /etc/shadow", "alice:$6$")
    c.type("sleep 1000 &")
    c.wait("$ ")
    c.type("exit")


def alice(c):
    c.wait("Name: ")
    c.type("alice")
    c.wait("Password: ")
    c.type("wrong")
    c.wait("is not right")
    print("ok     a wrong password")
    c.wait("Name: ")
    c.type("nobody")
    c.wait("Password: ")
    c.type("wrong")
    c.wait("is not right")
    print("ok     a name that is not there")
    c.log_in("alice", "rabbit hole")
    out, _ = c.run("ps")
    if "sleep" in out:
        raise smoke.Failure("what the owner left on the console still runs")
    c.ok("pwd", "/home/alice")
    c.ok("echo $USER in $HOME", "alice in /home/alice")
    c.ok("echo mine > diary")
    c.ok("cat /home/alice/diary", "mine")
    c.ok("mkdir box")
    c.ok("cp diary box/copy")
    c.ok("mv box/copy box/other")
    c.ok("rm box/other")
    c.ok("ls /etc", "passwd")
    c.ok("cat /etc/passwd", "alice:x:1001:1001:Alice Example:/home/alice:/bin/sh")
    c.ok("echo there > /tmp/of-alice")
    c.refused("cat /home/bob/letter", "secret-words")
    c.refused("cat ../bob/letter", "secret-words")
    c.refused("cp /home/bob/letter mine", "secret-words")
    c.refused("grep s /home/bob/letter", "secret-words")
    c.refused("cd /home/bob")
    c.refused("ls /home/bob", "letter")
    c.refused("cat /etc/shadow", "$6$")
    c.refused("rm /home/bob/letter")
    c.refused("rm /etc/shadow")
    c.refused("mv /etc/shadow /tmp/shadow")
    c.refused("mkdir /etc/new")
    c.refused("touch /etc/new")
    c.refused("echo x > /etc/passwd")
    c.refused("deluser bob")
    c.refused("usermod -l queen")
    c.refused("usermod -l queen oxide")
    c.refused("hostname wonderland")
    c.ask("poweroff", [], "$ ")
    c.ask("adduser eve", [("New password: ", "b"), ("again: ", "b")], "Only the computer's owner")
    c.wait("$ ")
    c.ask("passwd bob", [("New password: ", "b"), ("again: ", "b")], "Only the computer's owner")
    c.wait("$ ")
    c.ask("passwd", [("until now: ", "wrong"), ("New password: ", "b"), ("again: ", "b")], "not the right password")
    c.wait("$ ")
    c.ask("su bob", [("Password: ", "builder")], "Wait a moment")
    c.wait("$ ")
    c.ok("sleep 3")
    c.ask("su bob", [("Password: ", "builder")])
    c.ok("cat letter", "secret-words")
    c.refused("cat /home/alice/diary", "mine")
    c.refused("rm /tmp/of-alice")
    c.type("sleep 1000 &")
    c.wait("$ ")
    c.ask("exit", [])
    c.ok("pwd", "/home/alice")
    pid = re.search(r"^\s*(\d+)\b.*\bsleep\b", c.run("ps")[0], re.M).group(1)
    c.run("kill " + pid)
    if "sleep" not in c.run("ps")[0]:
        raise smoke.Failure("Alice ended a program of Bob's")
    print("ok     kill a program of Bob's (refused)")
    c.ask("passwd", [("until now: ", "rabbit hole"), ("New password: ", "looking glass"), ("again: ", "looking glass")], "is changed")
    c.wait("$ ")
    c.type("exit")
    c.log_in("oxide", "owner-1")
    c.ok("cat /home/alice/diary", "mine")
    c.type("poweroff")


def again(c):
    c.log_in("alice", "looking glass")
    c.refused("cat /home/bob/letter", "secret-words")
    c.type("exit")
    c.log_in("oxide", "owner-1")
    c.ok("deluser bob", "can no longer")
    c.refused("su bob -c true")
    c.ok("cat /home/bob/letter", "secret-words")
    c.ok("mkdir Documents")
    c.ok("echo kept > Documents/note")
    c.refused("usermod -l alice")
    c.refused("usermod -l ../robin")
    c.ok("hostname rustbox")
    c.ok("usermod -l robin", "is now robin")
    c.ok("usermod -l rabbit alice", "is now rabbit")
    # The shell that is running knows it, and goes along when its folder moves.
    c.ok("echo $USER in $HOME", "robin in /home/robin")
    c.ok("cd ~/Documents && cat note", "kept")
    c.ok("usermod -l magpie", "is now magpie")
    c.ok("pwd; cat note", "/home/magpie/Documents")
    c.ok("cd; whoami; pwd", "/home/magpie")
    c.ok("usermod -l robin", "is now robin")
    c.type("exit")
    c.log_in("robin", "owner-1")
    c.ok("echo $USER in $HOME", "robin in /home/robin")
    c.ok("cat Documents/note", "kept")
    c.ok("cat /home/rabbit/diary", "mine")
    c.refused("ls /Documents")
    c.refused("su oxide -c true")
    c.type("poweroff")


def renamed(c):
    c.log_in("robin", "owner-1")
    c.ok("hostname", "rustbox")
    c.ok("cat ~/Documents/note; whoami", "robin")
    c.ok("deluser rabbit", "can no longer")
    c.type("poweroff")


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("iso")
    p.add_argument("--log", default="smoke-accounts.log")
    p.add_argument("--qemu", default="qemu-system-x86_64")
    args = p.parse_args()
    args.nic, args.root_disk = "e1000", None
    with tempfile.TemporaryDirectory() as work:
        disk = os.path.join(work, "disk")
        with open(disk, "wb") as f:
            f.truncate(96 << 20)
        tool = lambda *a: subprocess.run(a, env={**os.environ, "PATH": PATH}, capture_output=True, text=True)
        tool("mke2fs", "-q", "-F", "-t", "ext2", "-j", "-J", "size=16", "-b", "4096", disk).check_returncode()
        for parts in ([first, alice], [again], [renamed]):
            c = Console(args, disk)
            try:
                for part in parts:
                    part(c)
                c.s.proc.wait(60)
            except (smoke.Failure, subprocess.TimeoutExpired) as e:
                print("\n".join(c.s.buf[c.s.pos - 1500:].decode(errors="replace").splitlines()[-25:]))
                sys.exit("FAILED: %s\nEverything is in %s" % (e, args.log))
            finally:
                c.s.close()
        r = tool("e2fsck", "-fn", disk)
        if r.returncode:
            sys.exit("FAILED: e2fsck\n" + r.stdout)
        kept = tool("debugfs", "-R", "stat /etc/shadow", disk).stdout
        if not re.search(r"Mode:\s+0600", kept):
            sys.exit("FAILED: others may read /etc/shadow\n" + kept)
    print("PASS")


main()
