#!/usr/bin/env python3
"""OxideOS on a PC as they are built now: SATA disks, USB keyboard and mouse (x86-64, QEMU).

Checks that it uses its own disk, and that it does not write to disks with something else
on them: a real computer has such.

Usage: test-hardware.py ISO --e2fsprogs DIR [--log FILE]
"""
import argparse, hashlib, importlib.util, os, socket, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("smoke", os.path.join(HERE, "smoke-headless.py"))
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)

KEYS = {" ": "spc", "\n": "ret", "/": "slash", "-": "minus", ".": "dot", ">": "shift-dot"}


def step(text):
    print("hardware: " + text, flush=True)


def digest(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


def disk(path, megabytes, label=None, e2=None, start=b"", sector0=None):
    with open(path, "wb") as f:
        f.truncate(megabytes << 20)
    if label:
        subprocess.run([os.path.join(e2, "mke2fs"), "-q", "-F", "-t", "ext2", "-b", "4096", "-L", label, path], check=True)
    if sector0:
        with open(path, "r+b") as f:
            f.write(sector0)
    return path


class Machine:
    def __init__(self, iso, log, work, disks):
        self.monitor = os.path.join(work, "monitor")
        command = ["qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-smp", "2", "-m", "1G", "-display", "none",
                   "-serial", "stdio", "-monitor", "unix:%s,server,nowait" % self.monitor, "-cdrom", iso, "-boot", "d",
                   "-device", "qemu-xhci,id=usb", "-device", "usb-kbd,bus=usb.0", "-device", "usb-mouse,bus=usb.0", "-net", "none"]
        for n, path in enumerate(disks):
            command += ["-drive", "if=none,id=d%d,format=raw,file=%s" % (n, path), "-device", "ide-hd,drive=d%d,bus=ide.%d" % (n, [0, 1, 3, 4][n])]
        self.serial = smoke.Serial(command, log)
        self.serial.expect(b"headless console", 90, "the console")
        self.serial.expect(smoke.PROMPT, 20, "the prompt")
        self.text = bytes(self.serial.buf)

    def tell(self, *lines):
        with socket.socket(socket.AF_UNIX) as s:
            s.connect(self.monitor)
            for line in lines:
                s.sendall(line.encode() + b"\n")
                time.sleep(0.08)

    def type(self, text):
        self.tell(*("sendkey " + KEYS.get(c, c) for c in text))

    def run(self, command, answer, seconds=20):
        self.serial.send(command.encode() + b"\r")
        self.serial.expect(answer, seconds, "the output of " + command)
        self.serial.expect(smoke.PROMPT, 20, "the prompt")


def main():
    p = argparse.ArgumentParser()
    p.add_argument("iso")
    p.add_argument("--e2fsprogs", default="")
    p.add_argument("--log", default="hardware.log")
    args = p.parse_args()
    with tempfile.TemporaryDirectory(prefix="oxhw") as work:
        at = lambda name: os.path.join(work, name)
        # A partition table with Linux partitions, one with Windows, and an empty disk.
        part = lambda kind, lba, n: bytes([0x80, 0, 0, 0, kind, 0, 0, 0]) + lba.to_bytes(4, "little") + n.to_bytes(4, "little")
        table = lambda kind: bytes(446) + part(kind, 2048, 100000) + bytes(48) + b"\x55\xaa"
        linux = disk(at("linux"), 64, sector0=table(0x83))
        inner = disk(at("inner"), 48, label="boot", e2=args.e2fsprogs)
        with open(linux, "r+b") as f, open(inner, "rb") as g:
            f.seek(1 << 20)
            f.write(g.read())
        foreign = [linux, disk(at("windows"), 64, sector0=table(7)), disk(at("data"), 64, label="data", e2=args.e2fsprogs)]
        empty = disk(at("empty"), 64)
        ours = disk(at("ours"), 256, label="OXIDEEXT2", e2=args.e2fsprogs)
        before = {path: digest(path) for path in foreign + [empty]}

        machine = None
        try:
            step("disks of other systems are left alone")
            machine = Machine(args.iso, args.log, work, foreign + [empty])
            assert machine.text.count(b"[sata] disk") == 4, "not all SATA disks were found"
            assert b"files will be lost" in machine.text, "it took somebody else's disk for its own"
            step("a USB keyboard types")
            machine.type("echo typed on usb\n")
            machine.serial.expect(b"\ntyped on usb", 10, "what the USB keyboard typed")
            machine.serial.expect(smoke.PROMPT, 10, "the prompt")
            machine.run("echo x > /tmp/x", b"")
            machine.run("sync", b"")
            machine.serial.close()
            for path in foreign + [empty]:
                assert digest(path) == before[path], "it wrote to the disk '%s'" % os.path.basename(path)

            step("its own SATA disk keeps files, also behind another one")
            for disks in ([ours], [foreign[1], ours]):
                machine = Machine(args.iso, args.log, work, disks)
                assert b"[sata] disk0: 256 MB, OxideOS" in machine.text, "its own disk was not recognised"
                if disks == [ours]:
                    machine.run("echo kept > /kept", b"")
                    machine.run("disktest", b"disktest: ALL OK", 90)
                    machine.run("sync", b"")
                else:
                    machine.run("cat /kept", b"\nkept")
                    machine.run("disktest check", b"disktest: ALL OK")
                machine.serial.close()
            assert digest(foreign[1]) == before[foreign[1]], "it wrote to the other disk"
            check = subprocess.run([os.path.join(args.e2fsprogs, "e2fsck"), "-fn", ours], capture_output=True, text=True)
            assert check.returncode == 0, "its disk has errors:\n" + check.stdout
        except (AssertionError, smoke.Failure) as e:
            print("hardware: FAIL: %s (serial output in %s)" % (e, args.log))
            return 1
        finally:
            if machine:
                machine.serial.close()
    step("PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
