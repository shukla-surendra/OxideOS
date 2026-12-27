# OxideOS ARM (AArch64) Port

OxideOS is being ported to 64-bit ARM (ARMv8-A, `aarch64`), feature by
feature, alongside the existing x86-64 implementation.  Both architectures
build from the same tree: portable code is shared, architecture-specific
code lives under `kernel/src/kernel/arch/<arch>/`.

Reference platform: **QEMU `virt` machine** (Cortex-A72, GICv2, PL011 UART,
ramfb framebuffer), booted via **Limine v9** on AAVMF (ARM UEFI firmware) —
the same bootloader and boot protocol as the x86-64 build, so the kernel
receives an identical environment on both architectures (higher-half
mapping, HHDM, memory map, framebuffer).

## Feature status

| # | Feature | x86-64 | aarch64 | Doc |
|---|---------|--------|---------|-----|
| 1 | Arch abstraction layer (`arch::cpu` facade, per-arch modules) | ✅ | ✅ | [01-arch-abstraction.md](01-arch-abstraction.md) |
| 2 | Boot: entry, exception vectors, serial console | ✅ GDT/IDT + COM1 | ✅ EL1 vectors + PL011 | [02-boot-and-exceptions.md](02-boot-and-exceptions.md) |
| 3 | Interrupt controller + timer + power | ✅ PIC + PIT + ACPI ports | ✅ GICv2/v3 + generic timer IRQ (100 Hz) + PSCI | [05-gic-timer-psci.md](05-gic-timer-psci.md) |
| 4 | Memory: frame allocator, heap, paging | ✅ 4-level x86 paging | ✅ shared with x86; TTBR0/1, 4 KB pages | [06, part 2](06-first-program-plan.md) |
| 5 | Framebuffer GUI desktop | ✅ | ✅ ramfb — compositor/window manager run unchanged | — |
| 6 | Scheduler context switch | ✅ | ✅ shared with x86; preemption by the timer | [06, part 4](06-first-program-plan.md) |
| 7 | User mode (EL0) + syscalls (SVC, Linux aarch64 ABI) | ✅ SYSCALL/SYSRET | ✅ `svc #0` is Linux with its ARM numbers, `svc #1` OxideOS's own calls | [07](07-linux-programs.md) |
| 8 | Disk: block driver + FAT/ext2 | ✅ ATA PIO | ✅ virtio-blk, SATA/AHCI (polled) + ext2 root, FAT16, MBR, diskfs | [04-virtio-blk.md](04-virtio-blk.md) |
| 9 | Input: keyboard + mouse | ✅ PS/2 | ✅ virtio-input (polled virtio-mmio) | 03-virtio-input.md |
| 10 | Networking | ✅ RTL8139/e1000/PCnet | ✅ e1000/e1000e (Intel 82574L) over PCIe, polled | [07](07-linux-programs.md) |
| 11 | Userspace programs (aarch64 builds) | ✅ | ✅ all in Rust; ARM packages and containers of Linux. Not the ones in x86 assembly | [07](07-linux-programs.md) |

✅ done · 🔜 next up · ⏳ planned

## Why the device story differs

The QEMU `virt` machine (and real ARM boards) has none of the legacy PC
hardware the x86-64 build drives.  Every x86 device needs an ARM-world
counterpart:

| Role | x86-64 (PC) | aarch64 (virt) |
|------|-------------|----------------|
| Serial console | 16550 UART at I/O port `0x3F8` | PL011 MMIO at `0x0900_0000` |
| Interrupt controller | 8259 PIC (port I/O) | GICv2 (MMIO distributor + CPU interface) or GICv3 (CPU interface in system registers) |
| Timer tick | 8253/8254 PIT, IRQ 0 | ARM generic timer (`CNTP_*` system registers), PPI 30 |
| Power off / reboot | ACPI PM / keyboard-controller reset ports | PSCI (`SYSTEM_OFF` / `SYSTEM_RESET` via SMC/HVC) |
| Disk | ATA PIO (ports `0x1F0`…) | virtio-blk (virtio-mmio) or SATA (AHCI), both polled |
| Keyboard/mouse | 8042 PS/2 (ports `0x60`/`0x64`) | virtio-input (virtio-mmio at `0x0a00_0000`, polled) |
| NIC | RTL8139 / e1000 / PCnet (PCI port I/O) | e1000e (memory-mapped, PCIe) |
| Discovery | PCI config ports `0xCF8`/`0xCFC`, ACPI | Device tree / ECAM PCIe, ACPI (AAVMF) |

There is **no port I/O on ARM at all** — every device is memory-mapped.
This is why the port starts with an abstraction layer rather than `#ifdef`s
scattered through drivers.

## Building and running

```bash
# x86-64 (unchanged)
make KARCH=x86_64        # ISO
make run                 # QEMU with GUI

# aarch64
make KARCH=aarch64       # ISO (BOOTAA64.EFI + kernel)
make KARCH=aarch64 run   # qemu-system-aarch64 -M virt, AAVMF firmware
make test-arm            # run the test programs on several machines, ~80 s

# persistent storage: create the FAT16 disk image once — every aarch64 run
# target then attaches it as a virtio-blk device automatically
make disk
```

The Rust toolchain file carries the `aarch64-unknown-none-softfloat` target (the
kernel must not use the vector registers of programs);
`kernel/linker-aarch64.ld` and the Makefile `KARCH` plumbing existed from
the Limine template and are used as-is.

## Porting rules

1. **No raw `asm!` outside `arch/<target>/`** (and arch-specific drivers).
   Portable code uses the `arch::cpu` facade (see doc 01).
2. **Same boot protocol on both arches.** Limine gives us the memory map,
   HHDM offset and framebuffer identically; code that only consumes Limine
   responses is already portable.
3. **x86-64 must stay green.** Every ARM feature lands only after
   `make KARCH=x86_64` still builds and boots.
4. **One feature = one commit**, each with its design doc in this
   directory.
