# Nuke built-in rules and variables.
MAKEFLAGS += -rR
.SUFFIXES:

# This is the name that our final executable will have.
# Change as needed.
override OUTPUT := kernel

# Convenience macro to reliably declare user overridable variables.
override USER_VARIABLE = $(if $(filter $(origin $(1)),default undefined),$(eval override $(1) := $(2)))

# Target architecture to build for. Default to x86_64.
$(call USER_VARIABLE,KARCH,x86_64)

ifeq ($(RUST_TARGET),)
    override RUST_TARGET := $(KARCH)-unknown-none
	ifeq ($(KARCH),riscv64)
    	override RUST_TARGET := riscv64gc-unknown-none-elf
	endif
    # The compiler must not use the vector registers in the kernel: they are
    # those of the running program.
    ifeq ($(KARCH),aarch64)
        override RUST_TARGET := aarch64-unknown-none-softfloat
    endif
endif

ifeq ($(RUST_PROFILE),)
    override RUST_PROFILE := dev
endif

# GUI=0 builds the headless kernel: no desktop, the userspace shell runs on
# the serial console instead (see src/console.rs).
$(call USER_VARIABLE,GUI,1)
ifeq ($(GUI),0)
    override CARGO_FEATURES := --no-default-features
endif
# PROGRAM_TESTS=1, for ARM: a kernel that runs its test programs at the start.
$(call USER_VARIABLE,PROGRAM_TESTS,0)
ifeq ($(PROGRAM_TESTS),1)
    override CARGO_FEATURES += --features program-tests
endif

override RUST_PROFILE_SUBDIR := $(RUST_PROFILE)
ifeq ($(RUST_PROFILE),dev)
    override RUST_PROFILE_SUBDIR := debug
endif

# Default target.
# pipefail: without it, tee hides a failed build and the old kernel gets used.
.PHONY: all
all: SHELL := /bin/bash
all:
	set -o pipefail; RUSTFLAGS="-C relocation-model=static" cargo build --target $(RUST_TARGET) --profile $(RUST_PROFILE) $(CARGO_FEATURES) 2>&1 | tee build.log
	cp target/$(RUST_TARGET)/$(RUST_PROFILE_SUBDIR)/$$(cd target/$(RUST_TARGET)/$(RUST_PROFILE_SUBDIR) && find . -maxdepth 1 -perm -111 -type f) kernel

.PHONY: doc
doc:
	cargo doc --no-deps --target $(RUST_TARGET)

.PHONY: test-syscalls
test-syscalls:
	rustc --edition=2024 --test tests/syscall_core.rs -o /tmp/oxideos-syscall-core-tests
	/tmp/oxideos-syscall-core-tests

# The driver for EC2's network card, against a card made of software.
.PHONY: test-ena
test-ena:
	rustc --edition=2024 --test tests/ena_core.rs -o /tmp/oxideos-ena-tests
	/tmp/oxideos-ena-tests

# Remove object files and the final executable.
.PHONY: clean
clean:
	cargo clean
	rm -rf kernel

.PHONY: distclean
distclean: clean
