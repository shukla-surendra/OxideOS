# A server on EC2

`make server` builds a disk image without the desktop: the kernel, a shell and
[`oci`](containers.md), which runs container images without Docker. An AMI made of it
starts an EC2 instance that you log in to with SSH and that runs nginx, a database or
a backend of yours.

> **Tested on EC2** on a `t3.micro`, on 31 December 2026: SSH, user data, nginx, PostgreSQL,
> stopping, starting again, and `poweroff`. Other types were only imitated in QEMU. If an instance can't be reached, see [below](#if-it-cannot-be-reached).

## Try it here first

```
make server
make run-server
```

This starts the image in the terminal, with its shell. Ctrl+A, then X ends QEMU.
`tools/test-server.py` tests the image as EC2 would use it: SSH key, user data, nginx, Redis
and PostgreSQL, stopping and starting again.

## Make the AMI

You need the `aws` command, set up for your account. See first what would happen:

```
python3 tools/make-ami.py --region us-east-1 --dry-run
```

Then the same without `--dry-run`. It writes about 60 MB to an EBS snapshot and registers
that as an AMI, private to your account. AWS charges for the snapshot as long as it exists.
The rights that it needs are at the top of the script.

## Start an instance

In the console, or with the names of your own key and security group:

```
aws ec2 run-instances --region us-east-1 --image-id ami-... --instance-type t3.micro \
    --key-name my-key --security-group-ids sg-... --user-data file://setup.sh
```

- **Type**: one with an Intel or AMD processor on Nitro: `t3`, `t3a`, `m5`, `c6i`, `m7a` and
  so on. Not Graviton (`t4g`, `m7g`), and nothing older (`t2`). OxideOS uses up to
  16 cores (tested in QEMU, not yet on EC2). 512 MB is enough for a small website.
- **Security group**: let in port 22 from your address, and the ports of your containers.
- **Internet**: the instance needs it on its first boot, to install the SSH server,
  and to get images: a public address, or a NAT gateway.
- **Disk**: 8 GB or more; the filesystem grows with the volume, up to 128 GB. If you enlarge the
  volume of an instance, reboot that afterwards.

Log in as `oxide` (or the name you gave the owner with `usermod -l`), with the key that you chose for the instance:

```
ssh -i my-key.pem oxide@<address>
oci run -d --restart --name web -p 80:80 nginx:alpine
```

## User data

A script that runs on the first boot of an instance. This one sets up a website, a
backend and its database:

```
#!/bin/sh
oci run -d --restart --name db -m 256m -e POSTGRES_PASSWORD=change-me -v /data/db:/var/lib/postgresql/data postgres:16-alpine
oci run -d --restart --name app -m 256m -e DATABASE_HOST=db ghcr.io/you/backend:latest
oci run -d --restart --name web -p 80:80 ghcr.io/you/website:latest
```

- It must start with `#!`. OxideOS's own `sh` runs it, whatever that line says: one command per
  line, `|`, `>`, `$VAR`, `#` for comments and `\` at the end of a line, but no `;`, `&&` or `if`.
- What it says is in `/var/log/cloud.log`. `cloud user-data` runs it again.
- Images must be for `linux/amd64`. An image built on an Apple Silicon Mac is for
  ARM, unless you build it with `--platform linux/amd64`.

## Private images

`oci login` keeps an account for a registry. For Amazon's ECR, from your own computer:

```
aws ecr get-login-password --region us-east-1 | ssh -i my-key.pem oxide@<address> \
    oci login --username AWS --password-stdin <account>.dkr.ecr.us-east-1.amazonaws.com
```

That is good for 12 hours, and only needed to get an image, not to run it. For `ghcr.io` and Docker
Hub, use a token that can only read. The password is on the disk of the instance, in `/var/lib/oci/logins`,
and so in every AMI and snapshot made of it; `oci logout` removes it.

## Stopping and starting

"Stop instance" is a press of the power button: containers get 10 seconds to end, so that
databases can save. `poweroff` in its shell does the same. Those with `--restart` start again with the instance, and all files are
kept. "Terminate" deletes the disk.

An AMI that you make of a running instance has its files and containers. An instance
started from that gets a new SSH host key and runs its own user data.

## Know the limits

- **Not for untrusted code, nor for secrets that matter.** Nobody has reviewed its security: its
  network code and its containers were never tested against attackers. File permissions
  are enforced, but whoever logs in with SSH may do everything. See [containers.md](containers.md#not-a-wall-against-bad-programs).
- **The filesystem has a journal**, so a crash does not damage it. What programs wrote in
  the last two seconds can be lost, unless they waited for the disk, as databases do. Still
  keep backups of a database somewhere else, for example with `pg_dump`. Images made before
  31 December 2026 have no journal.
- One network card, IPv4 only. Further EBS volumes are found, but not mounted.
- AVX and AVX2 work, AVX-512 is off. The clock is that of the instance's hardware; there is no NTP.
- Containers can't reach the metadata service (`169.254.169.254`), as is usual with Docker, so
  programs in them don't get the rights of the instance's IAM role.
- Systems Manager, the CloudWatch agent and EC2 Instance Connect don't work.

## If it cannot be reached

**Actions → Monitor and troubleshoot → Get system log** shows what the kernel said, or:

```
aws ec2 get-console-output --instance-id i-... --latest --output text
```

| Look for | It should say |
|---|---|
| `[nvme]` | `disk0: 8192 MB, OxideOS` |
| `[net] ENA` | an address, and `sending from the card` or `memory`; otherwise the reason |
| `[net] DHCP lease` | the private address of the instance |
| `cloud:` | `SSH is ready, for the user oxide` |

The **EC2 serial console**, if your account allows it, has the shell of the system.

## How it works

| | |
|---|---|
| `drivers/nvme.rs` | the disk: every EBS volume is an NVMe one |
| `drivers/net/ena_core.rs`, `ena.rs` | the network card; `make -C kernel test-ena` runs the first against a card made of software |
| `arch/x86_64/acpi.rs` | the power button, switching off, and a clock |
| `arch/x86_64/apic.rs` | a timer for machines where the old one doesn't work |
| `userspace/cloud` | the SSH key and the user data; it runs at boot if there is a file `/etc/cloud` |
| `tools/server-root` | files that are in the image from the start |
