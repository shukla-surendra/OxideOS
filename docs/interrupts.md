# Interrupts & CPU Setup — Design Notes

For the IDT/GDT/PIC walkthrough, see
[oxide_cocepts/02_interrupts_and_cpu.md](oxide_cocepts/02_interrupts_and_cpu.md)
and [study/02_interrupts.md](study/02_interrupts.md). This doc covers the
*why* behind the choices.

## PIC (8259), not APIC

Interrupt routing uses the legacy 8259 PIC (`kernel/src/kernel/drivers/pic.rs`),
remapping IRQ0–15 to vectors 32–47, rather than the Local/IO APIC.

- The PIC is simpler to program correctly (a handful of I/O-port writes vs.
  parsing ACPI's MADT table to discover LAPIC/IOAPIC addresses) and is
  sufficient for the devices, whose interrupts all go to the first core.
- The real cost is architectural, not implementation effort: PIC is
  inherently single-CPU-target — there's no way to route an interrupt to a
  specific core. The other cores therefore use their local APIC
  (`arch/x86_64/apic.rs`): for a timer of their own, and to interrupt
  each other. The first core uses that timer as well, for waits that end between two ticks
  ([scheduler.md](scheduler.md#exact-waits)). There is no IO APIC driver.

## Dual syscall ABI: `int 0x80` *and* `SYSCALL`/`SYSRET`

Both the legacy software-interrupt path (vector 128) and the fast
`SYSCALL`/`SYSRET` instruction pair (via `STAR`/`LSTAR`/`FMASK` MSRs, see
`kernel/src/kernel/sys/syscall_handler.rs`) are wired up, dispatching to the
same handler.

- This isn't redundancy — it's compatibility surface. Different libc/runtime
  combinations emit different syscall entry instructions (older or
  statically-linked code tends to use `int 0x80`; musl and most modern
  runtimes use `syscall`). Supporting only one would silently break whichever
  userspace binaries assume the other.
- The cost is two entry points to keep in sync (register conventions differ
  slightly — `SYSCALL` clobbers `rcx`/`r11` for return address/flags) rather
  than one, but both funnel into the same dispatch table immediately, so the
  duplication is contained to the two short asm trampolines.

## TSS: stack switch only, no IST

The TSS's `RSP0` field supplies the kernel stack for ring 3 → ring 0
transitions (interrupts and `int 0x80`/`syscall` from user mode). The IST
(Interrupt Stack Table) entries exist in the struct but aren't used — every
exception handler runs on the current stack rather than a dedicated
fault-isolation stack.

- This is a real gap, not a non-issue: a double fault or stack-overflow
  fault that occurs *because* the kernel stack is already corrupt has
  nowhere safe to land and will likely triple-fault instead of producing
  the BSOD crash-dump cleanly. Wiring `IST[0]` for the double-fault handler
  is cheap and is the most likely first thing to add here.

## The kernel's lock

One lock surrounds most of the kernel (`kernel/smp.rs`). Every interrupt takes it first, and so do
system calls and page faults, except for a few that are short and frequent, with interrupts masked, and it is given
back when a program goes on or the core has nothing to do. Inside, masking
interrupts (`cli`) is enough to protect shared state, as on a single core.
See [scheduler.md](scheduler.md#several-cores).
