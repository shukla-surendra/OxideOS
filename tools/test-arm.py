#!/usr/bin/env python3
"""Boot the ARM test kernel on several machines at the same time, wait for what its
test programs report on the serial port, and look at their files on the disk.

  tools/test-arm.py oxide_os-aarch64-tests.iso [--log DIR] [--e2fsprogs DIR]
                    [--machine NAME]... [--timeout SECONDS]

Machines: a72 and a76 are emulated. mac is the CPU of this computer, an Apple Silicon
Mac: only that one shows mistakes with caches. It is left out elsewhere.
"""
import argparse, os, platform, re, shutil, subprocess, sys, tempfile, threading, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
FIRMWARE = os.path.join(ROOT, "ovmf", "ovmf-%s-aarch64.fd")
MACHINES = {
    "a72": ["-M", "virt,gic-version=2", "-cpu", "cortex-a72"],
    "a76": ["-M", "virt,gic-version=2", "-cpu", "cortex-a76"],
    "mac": ["-M", "virt,gic-version=3", "-cpu", "host", "-accel", "hvf"],
}
PAGE = 4096

p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
p.add_argument("iso")
p.add_argument("--log", default="test-arm-logs", help="folder for the serial output (default: %(default)s)")
p.add_argument("--e2fsprogs", default="", help="folder of mke2fs, e2fsck and debugfs, if not in PATH")
p.add_argument("--machine", action="append", choices=MACHINES)
p.add_argument("--timeout", type=float, default=120, help="seconds for one machine (default: %(default)s)")
p.add_argument("--qemu", default="qemu-system-aarch64")
args = p.parse_args()


def is_mac(): return platform.system() == "Darwin" and platform.machine() == "arm64"


def e2(tool, *more):
    return subprocess.run([os.path.join(args.e2fsprogs, tool), *more], capture_output=True)


def expected_programs():
    """The C programs there should be, those that use musl if there was a compiler for
    them, and all of the former together."""
    names = [f[:-2] for f in sorted(os.listdir(os.path.join(ROOT, "userspace", "arm-tests"))) if f.endswith(".c")]
    musl = os.path.join(ROOT, "userspace", "bin", "aarch64", "tests", "musl")
    musl = os.listdir(musl) if os.path.isdir(musl) else []
    built = [f[:-4] for f in musl if f.endswith(".elf")]
    return sorted({*names, *built}) + ["all_c_programs"]


def look(log, ended):
    """What is wrong, by the serial output."""
    wrong = re.findall(r"^✗.*", log, re.M)
    if crash := re.search(r"!!! .*|KERNEL PANIC OCCURRED", log):
        said = [m[1].strip() for m in re.finditer(r"^(?:  File|  Line|Panic Message): (.*)", log, re.M)]
        return wrong + ["the kernel stopped: " + (": ".join(said) or crash[0])]
    summary = re.search(r"^Test programs: (.*)", log, re.M)
    if not summary:
        last = log.strip().splitlines()[-1:] or ["nothing"]
        return wrong + [f"{'QEMU ended' if ended else 'timeout'}; the last it said: {last[0]}"]
    reported = re.findall(r"^✓ program (\w+):", log, re.M)
    passed = set(reported)
    if twice := sorted(n for n in passed if reported.count(n) > 1): return wrong + ["two programs have the same name: " + ", ".join(twice)]
    if not re.fullmatch(rf"All {len(passed)} behave as they should", summary[1]): wrong.append(summary[0])
    wrong += [f"{name} did not run" for name in ["hello", "shared_file", *expected_programs()]
              if not re.search(rf"^[✓✗] program {name}:", log, re.M)]
    return wrong


def look_at_disk(disk):
    """Was the file that a program has in its memory written, and is all else in order?"""
    file = e2("debugfs", "-R", "cat /arm-test-file", disk).stdout
    letters = [bytes([c]) * PAGE for c in b"abc"]
    letters[0] = (1234).to_bytes(8, "little") + letters[0][8:]
    letters[2] = (5678).to_bytes(8, "little") + letters[2][8:]
    wrong = [] if file == b"".join(letters) else ["/arm-test-file on the disk is not what the programs wrote"]
    check = e2("e2fsck", "-fn", disk)
    if check.returncode: wrong.append("e2fsck: " + check.stdout.decode(errors="replace").strip()[-600:])
    # /inode/mode/uid/gid/name/size/ - deleted ones are listed too, with inode 0.
    if re.search(rb"^/[1-9]\d*/.*/c-files-", e2("debugfs", "-R", "ls -p /", disk).stdout, re.M): wrong.append("a program's files are left on the disk")
    return wrong


def test(name, tmp, results):
    log, disk, variables = (os.path.join(tmp, name + end) for end in (".log", ".img", ".fd"))
    shutil.copy(FIRMWARE % "vars", variables)
    with open(disk, "wb") as f: f.truncate(64 << 20)
    made = e2("mke2fs", "-q", "-F", "-t", "ext2", "-j", "-J", "size=16", "-b", str(PAGE), "-L", "OXIDEEXT2", disk)
    if made.returncode: results[name] = (0, ["mke2fs: " + made.stderr.decode()]); return
    open(log, "w").close()
    begin = time.monotonic()
    guest = subprocess.Popen(
        [args.qemu, *MACHINES[name], "-m", "2G", "-smp", os.environ.get("CORES", "4"), "-display", "none", "-no-reboot", "-serial", "file:" + log,
         "-device", "ramfb", "-device", "virtio-keyboard-device", "-device", "virtio-mouse-device",
         "-drive", "if=pflash,unit=0,format=raw,readonly=on,file=" + FIRMWARE % "code",
         "-drive", "if=pflash,unit=1,format=raw,file=" + variables,
         "-drive", "if=none,id=root,format=raw,file=" + disk, "-device", "virtio-blk-device,drive=root",
         "-netdev", "user,id=net", "-device", "e1000e,netdev=net",
         "-cdrom", args.iso], stderr=subprocess.PIPE)
    try:
        while True:
            ended = guest.poll() is not None
            with open(log, errors="replace") as f: said = f.read()
            if ended or re.search(r"^Test programs: .*\n|CPU parked|System halted", said, re.M) or time.monotonic() - begin > args.timeout: break
            time.sleep(.1)
    finally:
        guest.kill()
        complaint = guest.communicate()[1].decode(errors="replace").strip()
    wrong = look(said, ended)
    if ended and complaint: wrong.append("QEMU: " + complaint[-300:])
    if not wrong: wrong = look_at_disk(disk)
    os.makedirs(args.log, exist_ok=True)
    shutil.copy(log, os.path.join(args.log, name + ".log"))
    results[name] = (time.monotonic() - begin, wrong)


def main():
    names = args.machine or [m for m in MACHINES if m != "mac" or is_mac()]
    if "mac" not in names: print("test-arm: not on a real CPU, so mistakes with caches go unnoticed")
    results = {}
    with tempfile.TemporaryDirectory(prefix="test-arm") as tmp:
        threads = [threading.Thread(target=test, args=(n, tmp, results)) for n in names]
        for t in threads: t.start()
        for t in threads: t.join()
    for name in names:
        took, wrong = results.get(name, (0, ["the test itself failed"]))
        print(f"test-arm: {name}: {'FAIL' if wrong else 'ok'} in {took:.0f} s")
        for line in wrong: print("    " + line)
    failed = any(results.get(n, (0, True))[1] for n in names)
    print(f"test-arm: {'FAIL' if failed else 'PASS'} (serial output in {args.log}/)")
    return failed


sys.exit(main())
