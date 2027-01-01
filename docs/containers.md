# Containers

`oci` runs container images ("Docker images") on OxideOS, on x86-64 and ARM, each
with the images made for it. It gets them from Docker Hub or another registry,
without Docker and without a service in the background. The images are used as they
are.

```
oci run -d --name web -p 8080:80 nginx:alpine
oci ps
oci logs web
oci stop web
```

To run them on a server, see [ec2.md](ec2.md).

Tried with `alpine`, `nginx:alpine`, `redis:alpine`, `python:3-alpine`,
`debian:stable-slim`, `hello-world` and an image from `quay.io`.

A download that stalls or breaks off goes on where it stopped; after four tries without
progress `oci` gives up. `pkg` does the same.

## Commands

```
oci run [options] <image> [command]
    -d                 in the background
    --name <name>      its name
    -p <port>:<port>   a port of this machine for one of the container
    -v <dir>:<dir>     a folder of this machine for the container
    -e <name>=<value>  a variable
    -w <dir>           the directory to start in
    -u <user>          the user to run as
    --entrypoint <program>
    --restart          start it again whenever it ends (with -d)
    --rm               remove it when it ends (without -d)
oci ps | logs <name> | exec <name> <command>
oci stop <name>... | start <name>... | rm <name>...
oci stats              what the running ones use
oci stop --all         stop all until the next boot, as switching off does
oci start --all        start those with --restart, as each boot does
oci pull <image> | images | rmi <image>...
```

In QEMU the port must also be let through from your computer: add
`hostfwd=tcp:127.0.0.1:8080-:8080` to the `-netdev user` option.

## Postgres

```
oci run -d --restart --name db -p 5432:5432 -e POSTGRES_PASSWORD=example postgres:alpine
oci logs db
oci exec db psql -U postgres
```

Take a password of your own. Wait until the log says "ready to accept connections".
From another machine, connect to port 5432 at the address of OxideOS, which the menu at
the top right shows. In VMware Fusion that is your Mac, for example
`psql -h <address> -U postgres`.

The image needs about 450 MB, which a 2 GB disk with a few large programs on it may not
have: in VMware on a Mac, `make grow-vm-arm` makes the disk larger.

The database is in the container. It stays when the container stops or the machine
starts again, but `oci rm db` deletes it.

## Starting with the system

Containers made with `-d --restart` start at each boot, but not those that you
stopped with `oci stop <name>`. `/var/lib/oci/boot.log` says how it went.

Switching off, from the desktop or with `poweroff` and `reboot` in the shell, asks
containers to end first and then all other programs, so that databases can save.
A container that takes over 10 seconds is killed. Asking a second time switches off
at once. Closing the window of QEMU is like pulling the plug: nothing is asked.

## Memory

```
oci run -d --restart -m 256m --name db redis:alpine
oci stats
```

`oci stats` shows what each running container uses: processor over one second,
memory, its limit and its processes. Files that are cached don't count as memory.

When a container goes over its limit, its biggest process is ended. If that is its
first, the container ends with status 137, "out of memory", and `--restart` starts
it again. Programs that ask how much memory there is (`/proc/meminfo`, `sysinfo`)
are told the limit.

The limit is set when a container is made. Without one, a container may use all
memory; when the system has none left, the biggest process of all is ended, which
need not be the one at fault. Set limits on a server.

## Network

Each container has an address, `10.88.0.x`, its own `127.0.0.1` and all ports for
itself, so two can both use port 80. Containers reach each other by name:

```
oci run -d --restart --name db redis:alpine
oci run -d --restart --name app -v /site:/site python:3-alpine python3 /site/app.py
oci run -d --restart --name front -p 8080:80 -v /site/nginx:/etc/nginx/conf.d nginx:alpine
```

Here `app` connects to `db:6379`, and nginx has `proxy_pass http://app:8000;`.
Only port 8080 can be reached from other machines. On OxideOS itself it is
`http://127.0.0.1:8080`.

- A server that listens on `127.0.0.1` is for its own container only.
- `host` is OxideOS itself (`10.88.0.1`), for servers there that listen on all
  addresses. From OxideOS, containers have their address (see `oci ps`) but no name.
- A name is known while its container runs. All containers start in turn at boot, so
  a program must try again if another one is not up yet, or end: `--restart` starts it
  again. nginx, for one, ends if it can't find a name.
- A container can get another address when it starts again. Use names.
- If your own network is `10.88.0.x`, containers can't reach machines there.

## Not a wall against bad programs

A container keeps programs *tidy*, not *locked in*. Only run images you trust.

- **Files**: a container sees its own root and the folders given with `-v`.
  `/proc` and `/dev` are those of the system.
- **Processes**: it cannot send signals to processes outside. When its first process
  ends, the others are ended too.
- **Users**: programs start as root or the image's user and can change to another.
  Root may do everything with the container's files, all others are held to
  [file permissions](filesystem.md#who-may-do-what). Root in a container can also do
  everything in the folders that you give it with `-v`.
- **EC2**: its metadata service, which hands out the rights of the server, can't be reached.
- **Calls**: the native calls of OxideOS (windows, the raw kernel interface) are
  refused. There is no seccomp.
- **Limits**: only on memory (`-m`), and not a wall against malice: what the kernel
  keeps for a container, such as network buffers, is not counted. A container can use
  up the processor and the disk.

## Other limits

- **Network**: no IPv6. All containers are in one network; there are no separate ones.
- Programs use all processor cores, but only one at a time can be in the kernel.
- Private images need `oci login <registry> -u <user>`, which keeps the password in
  `/var/lib/oci/logins`, readable for you, and so for all programs that you start. Layers packed with zstd are refused.
- No `build`, no compose files, no Kubernetes interface.
- At most 16 connections wait to be accepted by a server.

## How it works

`oci` checks the SHA-256 of everything it gets and unpacks an image once, to
`/var/lib/oci/images`. It does so from inside the image's own root, so that links in
a layer can't lead out of it. A container in `/var/lib/oci/containers` consists of
hard links to those files. They are marked, and the kernel makes a private copy
of a marked file before the first change (`files::own`, `SHARED_FL` in `ext2.rs`).
Removing an image leaves its containers whole.

There are no virtual network cards. A socket of a container gets a port of the
system, the published one or one that only this machine can reach, and the kernel
translates the addresses that programs give and get (`drivers/net/socket.rs`).
`/etc/hosts` in a container is a link to `/proc/net/hosts`, which the kernel writes.

The kernel part is `proc/container.rs`: call 1900 puts a process into a container,
given by its name, root, folders and ports. Its children stay in it. Paths are kept
as the system sees them and translated on the way in and out.

A container in the background has one `oci` process that waits for it, writes its log
and restarts it, after 2 seconds at first and then ever longer.

`tools/test-oci.py ISO DISK` tests all this in QEMU, with a registry and an image it
makes itself.
