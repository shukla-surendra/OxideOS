//! x86-64 architecture-specific code: GDT/TSS, IDT, page tables, interrupt and
//! exception handlers, and the hand-written interrupt entry stubs.

pub mod acpi;
pub mod apic;
pub mod cores;
pub mod fpu;
pub mod gdt;
pub mod idt;
pub mod interrupts;
pub mod interrupts_asm;
pub mod page_table;
pub mod power;
pub mod signal_frame;
