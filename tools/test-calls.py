#!/usr/bin/env python3
"""Does the kernel refuse addresses that are not the program's?

Runs `calltest` as a user who is not the owner: every system call, with addresses of the
kernel, of nothing, and of memory that can only be read. Parts of them on several
machines at a time.

Usage: test-calls.py ISO [--jobs N] [--log PREFIX]
"""
import argparse, concurrent.futures, importlib.util, os, subprocess, sys

spec = importlib.util.spec_from_file_location("smoke", os.path.join(os.path.dirname(os.path.abspath(__file__)), "smoke-headless.py"))
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)
PARTS = [(0, 110), (111, 230), (231, 345), (346, 460)]


def run(args, part):
    options = argparse.Namespace(iso=args.iso, qemu=args.qemu, nic="e1000", root_disk=None)
    s = smoke.Serial(smoke.qemu_cmd(options), "%s-%d.log" % (args.log, part[0]))

    def ask(line, answers):
        s.send(line.encode() + b"\r")
        for a in answers:
            s.expect(a, 20, a.decode())
            s.send(b"pass-word\r")
        s.expect(smoke.PROMPT, 20, "the prompt")

    try:
        s.expect(b"Type 'help' for available commands", 240, "the shell")
        s.expect(smoke.PROMPT, 20, "the prompt")
        ask("passwd", [b"New password: ", b"again: "])
        ask("adduser bob", [b"New password: ", b"again: "])
        s.send(b"su bob -c calltest %d %d\r" % part)
        s.expect(b" calls, ", 300, "calltest to end")
        s.expect(b"\n", 10, "its verdict")
        said = [l for l in s.buf.decode(errors="replace").splitlines() if l.startswith("calltest: ")]
        return said[-1].endswith("ALL OK"), "calls %d to %d: %s" % (*part, "; ".join(l[10:] for l in said))
    except smoke.Failure as e:
        return False, "calls %d to %d: %s\n%s" % (*part, e, "\n".join(s.buf.decode(errors="replace").splitlines()[-15:]))
    finally:
        s.close()


p = argparse.ArgumentParser()
p.add_argument("iso")
p.add_argument("--jobs", type=int, default=min(4, os.cpu_count() or 1))
p.add_argument("--log", default="smoke-calls")
p.add_argument("--qemu", default="qemu-system-x86_64")
args = p.parse_args()
with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
    results = list(pool.map(lambda part: run(args, part), PARTS))
for _, text in results:
    print(text)
ok = all(r[0] for r in results)
if not ok and os.environ.get("CI"):
    # What the compiler there made of the lock, for the addresses above.
    kernel = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "kernel", "kernel")
    for name in ["3smp4lock", "3smp6unlock", "3smp4rest", "3smp5enter", "3smp5leave", "3smp9leave_for", "isr_common_handler", "isr_common_stub", "resume_user_context_trampoline"]:
        names = [l.split()[-1] for l in subprocess.run(["nm", kernel], capture_output=True, text=True).stdout.splitlines() if l.endswith(name) or name + "." in l]
        for n in names:
            print(subprocess.run(["objdump", "-d", "--no-show-raw-insn", "--disassemble=" + n, kernel], capture_output=True, text=True).stdout[:9000])
print("PASS" if ok else "FAILED")
sys.exit(not ok)
