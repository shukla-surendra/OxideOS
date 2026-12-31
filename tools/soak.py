#!/usr/bin/env python3
"""Run the server image for hours under load, and see whether it holds out.

nginx, Redis and PostgreSQL run in containers while this fetches pages, counts in both
databases, and starts a short-lived container again and again. Every minute it notes
the free memory and how fast answers come. In the end the counts must be right, the memory must
not have shrunk all the time, and the filesystem must be whole.

Usage: soak.py [IMAGE] [--hours H] [--log FILE] [--csv FILE]
"""
import argparse, importlib.util, os, re, shutil, subprocess, sys, tempfile, time, urllib.request

spec = importlib.util.spec_from_file_location("server", os.path.join(os.path.dirname(os.path.abspath(__file__)), "test-server.py"))
server = importlib.util.module_from_spec(spec)
spec.loader.exec_module(server)
Failure = server.Failure


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("image", nargs="?", default="oxide_os-server.img")
    p.add_argument("--hours", type=float, default=24)
    p.add_argument("--uefi")
    p.add_argument("--log", default="soak.log")
    p.add_argument("--csv", default="soak.csv")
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
            subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "test", "-f", os.path.join(work, "key")], check=True)
            shutil.copy(os.path.join(work, "key.pub"), os.path.join(info, "meta-data_public-keys_0_openssh-key"))
            with open(os.path.join(info, "meta-data_instance-id"), "w") as f:
                f.write("i-0000000000000001")
            disk = os.path.join(work, "disk.qcow2")
            subprocess.run(["qemu-img", "create", "-q", "-f", "qcow2", "-F", "raw", "-b", os.path.abspath(args.image), disk, "20G"], check=True)
            machine = server.Machine(work, disk, args)
            machine.expect("cloud: SSH is ready", 180)
            machine.ssh("oci run -d --restart --name web -p 80:80 nginx:alpine", 600)
            machine.ssh("oci run -d --restart --name cache redis:alpine", 600)
            machine.ssh("oci run -d --restart --name db -e POSTGRES_PASSWORD=test -v /data/db:/var/lib/postgresql/data postgres:16-alpine", 600)
            machine.ssh("oci pull alpine", 300)
            sql = "oci exec db psql -h 127.0.0.1 -U postgres -tAc "
            machine.until(sql + "'create table t (n int)'", "CREATE TABLE", 300)

            begun, rounds, pages, samples = time.monotonic(), 0, 0, []
            print("soak: everything runs; %g hours of load begin" % args.hours, flush=True)
            with open(args.csv, "w") as csv:
                csv.write("minutes,free_kb,pages,slowest_ms\n")
                while time.monotonic() - begun < args.hours * 3600:
                    until, slowest = time.monotonic() + 60, 0
                    for _ in range(300):
                        at = time.monotonic()
                        with urllib.request.urlopen("http://127.0.0.1:%d/" % machine.web_port, timeout=30) as r:
                            if b"Welcome to nginx" not in r.read():
                                raise Failure("a wrong page")
                        pages, slowest = pages + 1, max(slowest, time.monotonic() - at)
                        time.sleep(.05)
                    rounds += 1
                    machine.ssh("oci exec cache redis-cli incr rounds")
                    machine.ssh(sql + "'insert into t values (%d)'" % rounds)
                    if machine.ssh("oci run --rm alpine echo fine").strip().splitlines()[-1:] != ["fine"]:
                        raise Failure("a new container did not run")
                    free = int(re.search(r"MemFree:\s+(\d+)", machine.ssh("cat /proc/meminfo")).group(1))
                    minutes = (time.monotonic() - begun) / 60
                    samples.append(free)
                    csv.write("%.1f,%d,%d,%d\n" % (minutes, free, pages, slowest * 1000))
                    csv.flush()
                    if rounds % 30 == 1:
                        print("soak: %.0f min, %d pages, %d MB free, slowest answer %d ms" % (minutes, pages, free // 1024, slowest * 1000), flush=True)
                    time.sleep(max(0, until - time.monotonic()))

            print("soak: %d rounds and %d pages; now the results" % (rounds, pages), flush=True)
            if int(machine.ssh("oci exec cache redis-cli get rounds")) != rounds:
                raise Failure("Redis counted wrong")
            if machine.ssh(sql + "'select count(*), max(n) from t'").strip() != "%d|%d" % (rounds, rounds):
                raise Failure("PostgreSQL lost something")
            print(machine.ssh("oci stats").rstrip())
            machine.press_power()
            bad = re.search(r".*(PANIC|EXCEPTION|out of memory).*", machine.shown())
            if bad:
                raise Failure(bad.group(0))
            # The caches fill up in the first quarter.
            rest = samples[len(samples) // 4:]
            if len(rest) >= 20:
                part = len(rest) // 4
                first, last = sorted(rest[:part])[part // 2], sorted(rest[-part:])[part // 2]
                print("soak: free memory went from %d to %d MB after the first quarter" % (first // 1024, last // 1024))
                if last < first * .95:
                    raise Failure("memory gets lost")
            raw = os.path.join(work, "disk.raw")
            subprocess.run(["qemu-img", "convert", "-O", "raw", disk, raw], check=True)
            r = subprocess.run([e2fsck, "-fn", "%s?offset=%d" % (raw, server.ROOT)], capture_output=True, text=True)
            if r.returncode != 0:
                raise Failure("e2fsck: " + r.stdout[-2000:])
        except (Failure, OSError, subprocess.TimeoutExpired) as e:
            print("soak: FAIL: %s (transcript in %s)" % (e, args.log), file=sys.stderr)
            return 1
        finally:
            if machine:
                machine.close()
    print("soak: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
