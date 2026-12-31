#!/usr/bin/env python3
"""Make an AMI for EC2 of the server image, with the `aws` command.

Writes the image straight into an EBS snapshot (only the blocks that have something
in them), and registers that as an AMI. It needs no S3 bucket and no import role, but
these rights: ebs:StartSnapshot, ebs:PutSnapshotBlock, ebs:CompleteSnapshot,
ec2:DescribeSnapshots, ec2:RegisterImage.

This makes things in your AWS account that cost money: the snapshot, by what is in it,
for as long as you keep it. With --dry-run it only says what it would do.

Usage: make-ami.py [IMAGE] [--region R] [--profile P] [--name NAME] [--dry-run]
"""
import argparse, base64, concurrent.futures, hashlib, json, os, shlex, subprocess, sys, tempfile, time

BLOCK = 512 * 1024  # the only size there is
GB = 1 << 30


def blocks(path):
    """Number and content of each block that is not all zeros. Skips holes quickly."""
    size = os.path.getsize(path)
    with open(path, "rb") as f:
        at = 0
        while at < size:
            try:
                at = max(at, f.seek(at, os.SEEK_DATA) // BLOCK * BLOCK)
            except OSError:
                return  # only a hole is left
            f.seek(at)
            data = f.read(BLOCK)
            if data.strip(b"\0"):
                yield at // BLOCK, data.ljust(BLOCK, b"\0")
            at += BLOCK


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("image", nargs="?", default="oxide_os-server.img")
    p.add_argument("--region")
    p.add_argument("--profile")
    p.add_argument("--name", default="oxideos-" + time.strftime("%Y%m%d-%H%M%S"))
    p.add_argument("--dry-run", action="store_true")
    args = p.parse_args()

    size = os.path.getsize(args.image)
    with open(args.image, "rb") as f:
        if size % GB or f.read(512)[510:] != b"\x55\xaa":
            sys.exit("%s is no disk image of whole gigabytes; make one with: make server" % args.image)
    base = ["aws", "--output", "json"]
    for option in "region", "profile":
        if getattr(args, option):
            base += ["--" + option, getattr(args, option)]

    def aws(*command):
        command = base + [str(c) for c in command]
        for attempt in range(5):
            r = subprocess.run(command, capture_output=True, text=True)
            if r.returncode == 0:
                return json.loads(r.stdout) if r.stdout.strip() else {}
            # Only sending a block may be done twice.
            if "put-snapshot-block" not in command or attempt == 4:
                raise RuntimeError("%s\n%s" % (shlex.join(command), r.stderr.strip()))
            time.sleep(2 ** attempt)

    def register(snapshot):
        disk = {"DeviceName": "/dev/xvda", "Ebs": {"SnapshotId": snapshot, "VolumeType": "gp3", "DeleteOnTermination": True}}
        return ["ec2", "register-image", "--name", args.name, "--description", "OxideOS: runs container images",
                "--architecture", "x86_64", "--virtualization-type", "hvm", "--boot-mode", "uefi-preferred", "--ena-support",
                "--imds-support", "v2.0", "--root-device-name", "/dev/xvda", "--block-device-mappings", json.dumps([disk])]

    if args.dry_run:
        count = sum(1 for _ in blocks(args.image))
        print("Would write %d blocks, %d MB, to a new snapshot of %d GB, and then:" % (count, count // 2, size // GB))
        print(shlex.join(base + register("snap-...")))
        return

    snapshot = aws("ebs", "start-snapshot", "--volume-size", size // GB, "--description", args.name)["SnapshotId"]
    print("Snapshot %s" % snapshot, flush=True)
    try:
        with tempfile.TemporaryDirectory() as work, concurrent.futures.ThreadPoolExecutor(16) as pool:
            def put(index, data):
                file = os.path.join(work, str(index))
                with open(file, "wb") as f:
                    f.write(data)
                checksum = base64.b64encode(hashlib.sha256(data).digest()).decode()
                aws("ebs", "put-snapshot-block", "--snapshot-id", snapshot, "--block-index", index, "--block-data", file,
                    "--data-length", BLOCK, "--checksum", checksum, "--checksum-algorithm", "SHA256")
                os.unlink(file)

            sending = [pool.submit(put, *b) for b in blocks(args.image)]
            try:
                for n, done in enumerate(concurrent.futures.as_completed(sending), 1):
                    done.result()
                    print("\r%d of %d blocks" % (n, len(sending)), end="", flush=True)
            except BaseException:
                pool.shutdown(cancel_futures=True)
                raise
        print()
        aws("ebs", "complete-snapshot", "--snapshot-id", snapshot, "--changed-blocks-count", len(sending))
        aws("ec2", "wait", "snapshot-completed", "--snapshot-ids", snapshot)
        ami = aws(*register(snapshot))["ImageId"]
    except (RuntimeError, KeyboardInterrupt) as e:
        sys.exit("\n%s\n\nThe snapshot is still there. To remove it:\n  %s" % (
            e or "Interrupted", shlex.join(base[:1] + base[3:] + ["ec2", "delete-snapshot", "--snapshot-id", snapshot])))
    print("AMI %s, named %s. How to start it: docs/ec2.md" % (ami, args.name))


if __name__ == "__main__":
    main()
