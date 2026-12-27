# 07 — Our programs, Linux programs, and the network on ARM

Status: **done**. The ARM build runs the shell, our other programs, containers, and
packages of Alpine Linux up to Firefox. To test it: `make test-arm`.

## Three ways into the kernel

| Instruction | Calls | Used by |
|---|---|---|
| `svc #0` | Linux, with its ARM numbers | Linux programs |
| `svc #1` | OxideOS's own | Our programs |
| `svc #2` | Linux, with its x86-64 numbers | Our programs (`oxide_rt::linux_call`) |

The kernel knows the calls of Linux by their x86-64 numbers. `arch/aarch64/linux_calls.rs`
translates the ARM ones: a table of numbers, the order of `clone`'s arguments, and the
`open` flags that differ. ARM lacks the older calls (`open`, `fork`, `pipe`), but not
the newer ones that do the same.

A call that waits is made again by going back to the `svc` instruction. So the
translation never changes the saved registers; it works on a copy, `Call` in
`sys/linux_entry.rs`, which both processors use.

Different, too: `struct stat` (128 bytes, `fs/vfs.rs`) and the frame of a signal handler
(`arch/aarch64/signal_frame.rs`), which holds the vector registers as Linux has them.

## Random numbers

ARM processors need not have an instruction for them. `random.rs` uses `RNDR` where it
exists, and else small differences in timing, mixed with ChaCha20.

## Network

`drivers/net/e1000.rs` drives the e1000e as well. On ARM its registers are
memory-mapped, and in VMware above 4 GB, so `arch/aarch64/pci.rs` maps them. `cpu::device_fence()`
keeps the order between writing a descriptor and telling the card. The card is polled.

## Building

`make KARCH=aarch64` builds `userspace/` for `aarch64-unknown-none` into
`userspace/bin/aarch64/`. The programs in x86 assembly are left out. The C tests with musl
need `aarch64-linux-musl-gcc`; without it they are left out.

## Not there

- The installer, and the headless tests on the serial console.
- `get_mempolicy`, `seccomp`, `inotify`, `recvmmsg`: Firefox does without.
