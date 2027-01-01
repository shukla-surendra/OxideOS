#!/usr/bin/env python3
"""Is the filesystem whole after a power cut, whenever that happens?

QEMU keeps a log of all that the kernel writes to its disk while `disktest crash` writes
and deletes files. From this the test makes the disk as it is after a cut at many moments:
all up to the last flush is there, and of what was written after it, a random part, as
drives store that in any order. Then e2fsck reads the journal, must find nothing wrong,
and the files must be right. Some of the disks OxideOS starts from instead, which must
repair them itself.

Usage: test-journal.py ISO [--cuts N] [--boots N] [--rounds N] [--no-journal] [--seed N]
"""
import argparse, concurrent.futures, importlib.util, os, random, re, shutil, struct, subprocess, sys, tempfile

spec = importlib.util.spec_from_file_location("smoke", os.path.join(os.path.dirname(os.path.abspath(__file__)), "smoke-headless.py"))
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)
PATH = os.environ["PATH"] + ":/usr/sbin:/sbin:/opt/homebrew/opt/e2fsprogs/sbin:/usr/local/opt/e2fsprogs/sbin"


def tool(name):
    return shutil.which(name, path=PATH) or sys.exit(name + " not found: install e2fsprogs")


def read_log(path):
    """The flushes (None) and the writes (offset, data), in the format of Linux's dm-log-writes."""
    entries = []
    with open(path, "rb") as f:
        size = struct.unpack("<QQQI", f.read(28))[3]
        f.seek(size)
        while len(head := f.read(size)) == size:
            sector, count, flags, _ = struct.unpack("<QQQQ", head[:32])
            if not count and not flags:
                break
            if flags & 1:
                entries.append(None)
            if count and not flags & 4:
                entries.append((sector * size, f.read(count * size)))
    return entries


def files_wrong(folder):
    """What `disktest crash` left behind: see there."""
    crash = os.path.join(folder, "crash")
    numbers = sorted(int(n[2:]) for n in os.listdir(crash) if n.startswith("f-")) if os.path.isdir(crash) else []
    if not numbers:
        return None
    last = numbers[-1]
    if not set(range(max(1, last - 6), last + 1)) <= set(numbers) or len(numbers) > 9:
        return "files are missing or left: %s" % numbers
    for n in numbers:
        with open(os.path.join(crash, "f-%d" % n), "rb") as f:
            data = f.read()
        if data != bytes([97 + n % 26]) * (1000 + n * 7919 % 60000):
            return "f-%d has wrong contents" % n
    with open(os.path.join(crash, "log"), "rb") as f:
        log = f.read()
    for n in range(max(1, last - 120), last + 1):
        if struct.unpack_from("<i", log, n * 512 % 65536)[0] != n:
            return "the log has no %d, but there is a f-%d" % (n, last)
    return None


def start_from(disk, args):
    """Start OxideOS from a disk, and switch it off."""
    s = smoke.Serial(smoke.qemu_cmd(args) + ["-drive", "file=%s,format=raw,if=ide,index=3" % disk], disk + ".log")
    try:
        s.expect(b"Root filesystem: ext2", 240, "the root filesystem")
        s.expect(smoke.PROMPT, 240, "the prompt")
        s.send(b"poweroff\r")
        s.proc.stdout.read()
        s.proc.wait(60)
    except smoke.Failure as e:
        raise smoke.Failure("%s\nThe last it said:\n%s" % (e, s.buf[-1500:].decode(errors="replace")))
    finally:
        s.close()
        os.remove(disk + ".log")
    return b"blocks from the journal" in s.buf


def look(disk, boot=None):
    """One disk after a cut: what is wrong with it, or None."""
    try:
        if boot:
            boot.replayed.append(start_from(disk, boot))
        else:
            r = subprocess.run([tool("e2fsck"), "-p", disk], capture_output=True, text=True)
            if r.returncode > 1:
                return "e2fsck -p: " + (r.stdout + r.stderr)[-500:]
        r = subprocess.run([tool("e2fsck"), "-fn", disk], capture_output=True, text=True)
        if r.returncode:
            return "e2fsck: " + r.stdout[-700:]
        with tempfile.TemporaryDirectory(dir=os.path.dirname(disk)) as out:
            subprocess.run([tool("debugfs"), "-R", "rdump /crash " + out, disk], capture_output=True)
            return files_wrong(out)
    except (smoke.Failure, subprocess.TimeoutExpired) as e:
        return "OxideOS does not start from it: %s" % e
    finally:
        os.remove(disk)


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("iso")
    p.add_argument("--cuts", type=int, default=1500)
    p.add_argument("--boots", type=int, default=6)
    p.add_argument("--rounds", type=int, default=150)
    p.add_argument("--no-journal", action="store_true", help="to see the test fail")
    p.add_argument("--seed", type=int, default=random.randrange(10 ** 6))
    p.add_argument("--log", default="smoke-journal.log")
    p.add_argument("--qemu", default="qemu-system-x86_64")
    p.add_argument("--keep", help="copy a disk with a fault here, as it was before e2fsck")
    args = p.parse_args()
    args.nic, args.root_disk = "e1000", None
    rnd = random.Random(args.seed)
    with tempfile.TemporaryDirectory() as work:
        disk, base, log = (os.path.join(work, n) for n in ("disk", "base", "log"))
        with open(disk, "wb") as f:
            f.truncate(96 << 20)
        open(log, "wb").close()
        subprocess.run([tool("mke2fs"), "-q", "-F", "-t", "ext2", "-b", "4096", *([] if args.no_journal else ["-j", "-J", "size=16"]), disk], check=True)
        shutil.copy(disk, base)
        s = smoke.Serial(smoke.qemu_cmd(args) + [
            "-blockdev", "driver=file,node-name=file,filename=" + disk, "-blockdev", "driver=file,node-name=log,filename=" + log,
            "-blockdev", "driver=blklogwrites,node-name=logged,file=file,log=log", "-device", "ide-hd,drive=logged,bus=ide.1,unit=1"], args.log)
        try:
            s.expect(b"Root filesystem: ext2", 180, "the root filesystem")
            s.expect(b"headless console", 180, "the console")
            s.expect(smoke.PROMPT, 30, "the prompt")
            s.send(b"disktest crash %d\r" % args.rounds)
            s.expect(b"disktest: ALL OK", 300, "disktest to end")
        except smoke.Failure as e:
            sys.exit("journal: FAIL: %s (transcript in %s)" % (e, args.log))
        finally:
            s.close()

        entries = read_log(log)
        cuts = sorted(rnd.sample(range(1, len(entries)), min(args.cuts, len(entries) - 1)))
        print("journal: %d writes, %d flushes; %d power cuts (seed %d)" % (sum(e is not None for e in entries), entries.count(None), len(cuts), args.seed), flush=True)
        wrong, waiting, args.replayed = [], {}, []
        boots = set(rnd.sample(cuts, min(args.boots, len(cuts))))
        with open(base, "r+b") as whole, concurrent.futures.ThreadPoolExecutor(6) as pool:
            since, at = [], 0
            for cut in cuts:
                for e in entries[at:cut]:
                    if e:
                        since.append(e)
                        continue
                    for offset, data in since:
                        os.pwrite(whole.fileno(), data, offset)
                    since = []
                at = cut
                name = os.path.join(work, "cut-%d" % cut)
                subprocess.run(["cp", *(["-c"] if sys.platform == "darwin" else ["--sparse=always"]), base, name], check=True)
                share = rnd.choice([0, .5, .9, 1])
                with open(name, "r+b") as f:
                    for offset, data in since:
                        # Drives store sectors, not blocks.
                        step = 512 if rnd.random() < .3 else len(data)
                        for i in range(0, len(data), step):
                            if rnd.random() < share:
                                os.pwrite(f.fileno(), data[i:i + step], offset + i)
                if args.keep:
                    shutil.copy(name, name + ".kept")
                waiting[pool.submit(look, name, args if cut in boots else None)] = cut
                while len(waiting) - sum(f.done() for f in waiting) > 12:
                    concurrent.futures.wait([f for f in waiting if not f.done()], return_when="FIRST_COMPLETED")
            for f, cut in waiting.items():
                if f.result():
                    wrong.append((cut, f.result()))
        if wrong and args.keep:
            shutil.copy(os.path.join(work, "cut-%d.kept" % wrong[0][0]), args.keep)
    print("journal: OxideOS started from %d of the disks, %d had something in the journal" % (len(args.replayed), sum(args.replayed)))
    for cut, text in wrong[:3]:
        print("journal: cut at %d: %s" % (cut, text), file=sys.stderr)
    print("journal: %s" % ("FAIL: %d of %d disks are damaged" % (len(wrong), len(cuts)) if wrong else "PASS"))
    return bool(wrong)


if __name__ == "__main__":
    sys.exit(main())
