NASM      := nasm
# The processor to build for. Programs for ARM go to a folder of their own.
KARCH     ?= x86_64
ifeq ($(KARCH),aarch64)
BINDIR    := bin/aarch64
else
BINDIR    := bin
endif
CARGO     := cargo

# Linux (Ubuntu, the reference dev platform) uses distro-packaged
# cross-compilers at fixed paths. macOS has neither, so Homebrew's
# FiloSottile/musl-cross tap (`brew install FiloSottile/musl-cross/musl-cross`)
# stands in for both: it's a real gcc, and since c-programs below is built
# freestanding (-nostdlib -nostartfiles, no libc calls), a musl-targeted gcc
# works identically to a glibc-targeted one for it.
UNAME_S := $(shell uname -s)
ifeq ($(UNAME_S),Darwin)
CC_LINUX_GNU := x86_64-linux-musl-gcc
MUSL_GCC     := x86_64-linux-musl-gcc
else
CC_LINUX_GNU := x86_64-linux-gnu-gcc
MUSL_GCC     := /usr/bin/musl-gcc
endif

# musl's shared C library, which is also the dynamic linker. The kernel carries
# a copy for programs that use shared libraries. Ubuntu's musl-gcc is a wrapper
# that answers -print-file-name with glibc's, so look in musl's own place first.
MUSL_LIBC = $(firstword $(wildcard /usr/lib/x86_64-linux-musl/libc.so /lib/ld-musl-x86_64.so.1 \
                                   $(shell $(MUSL_GCC) -print-file-name=libc.so)))

SRCS := hello.asm counter.asm sysinfo.asm input.asm \
        fib.asm primes.asm countdown.asm spinner.asm filetest.asm
BINS := $(SRCS:%.asm=$(BINDIR)/%.bin)

# Rust programs (output = bin/<name>.elf)
RUST_BINS := $(BINDIR)/hello_rust.elf

.PHONY: all clean rust-programs c-programs musl-programs doc

# ARM: no programs in x86 assembly. The C ones are part of the test image (arm-tests).
ifeq ($(KARCH),aarch64)
all: rust-programs
else
all: $(BINDIR) $(BINS) c-programs musl-programs rust-programs
endif

doc: oxide-net/certs/ca-roots.der
	$(CARGO) doc --no-deps --workspace

$(BINDIR):
	mkdir -p $(BINDIR)

$(BINDIR)/%.bin: %.asm
	$(NASM) -f bin -o $@ $<

# ── C programs (gcc, no stdlib, Linux syscall ABI) ────────────────────────────
c-programs: $(BINDIR)
	$(CC_LINUX_GNU) -static -nostdlib -nostartfiles \
	    -O2 -fno-stack-protector -fno-asynchronous-unwind-tables \
	    -o $(BINDIR)/hello_c.elf hello_c/hello_c.c

# ── Test programs for ARM (C without a library), for `make test-arm` ──────────
# They become part of the kernel that runs them (kernel/build.rs).
ifeq ($(UNAME_S),Darwin)
ARM_GCC := aarch64-linux-musl-gcc
else
ARM_GCC := aarch64-linux-gnu-gcc
endif
ARM_TEST_DIR := bin/aarch64/tests
ARM_TESTS := $(patsubst arm-tests/%.c,$(ARM_TEST_DIR)/%.elf,$(wildcard arm-tests/*.c))
# And those of x86 that use musl, if there is a compiler for that.
ARM_MUSL_GCC := aarch64-linux-musl-gcc
ifneq ($(shell command -v $(ARM_MUSL_GCC) 2>/dev/null),)
ARM_MUSL_TESTS := $(patsubst %,$(ARM_TEST_DIR)/musl/%.elf,musl_test threadtest ipctest disktest signaltest ptytest nettest vmtest coretest)
ARM_TESTS += $(ARM_MUSL_TESTS)
endif

$(ARM_MUSL_TESTS): $(ARM_TEST_DIR)/musl/%.elf: hello_musl/%.c
	@mkdir -p $(@D)
	$(ARM_MUSL_GCC) -static -O2 -Wall -o $@ $<

.PHONY: arm-tests
arm-tests: $(ARM_TESTS)
	@# not those of a source that is gone
	@rm -f $(filter-out $(ARM_TESTS),$(wildcard $(ARM_TEST_DIR)/*.elf $(ARM_TEST_DIR)/musl/*.elf))

$(ARM_TEST_DIR)/%.elf: arm-tests/%.c arm-tests/oxide.h
	@command -v $(ARM_GCC) >/dev/null || { echo "$(ARM_GCC) not found: run install_dep.sh"; exit 1; }
	@mkdir -p $(@D)
	$(ARM_GCC) -static -no-pie -nostdlib -ffreestanding -O2 -Wall -Werror -Wno-unused -fno-stack-protector \
	    -mno-outline-atomics -fno-tree-loop-distribute-patterns -Wl,--build-id=none -o $@ $<

# ── musl-libc C programs (static, no syscall wrapper needed) ─────────────────
musl-programs: $(BINDIR)
	$(MUSL_GCC) -static -O2 -o $(BINDIR)/hello_musl.elf hello_musl/hello_musl.c
	$(MUSL_GCC) -static -O2 -o $(BINDIR)/musl_test.elf  hello_musl/musl_test.c
	$(MUSL_GCC) -static -O2 -o $(BINDIR)/threadtest.elf hello_musl/threadtest.c
	$(MUSL_GCC) -static -O2 -Wall -o $(BINDIR)/ipctest.elf hello_musl/ipctest.c
	$(MUSL_GCC) -static -O2 -Wall -o $(BINDIR)/disktest.elf hello_musl/disktest.c
	$(MUSL_GCC) -static -O2 -Wall -o $(BINDIR)/signaltest.elf hello_musl/signaltest.c
	$(MUSL_GCC) -static -O2 -Wall -o $(BINDIR)/ptytest.elf hello_musl/ptytest.c
	$(MUSL_GCC) -static -O2 -Wall -o $(BINDIR)/nettest.elf hello_musl/nettest.c
	$(MUSL_GCC) -static -O2 -Wall -o $(BINDIR)/vmtest.elf hello_musl/vmtest.c
	$(MUSL_GCC) -static -O2 -Wall -o $(BINDIR)/coretest.elf hello_musl/coretest.c
	$(MUSL_GCC) -static -O2 -Wall -o $(BINDIR)/waylandtest.elf hello_musl/waylandtest.c
	$(MAKE) -C sharedtest CC=$(MUSL_GCC) OUT=$(abspath $(BINDIR))
	cp $(or $(MUSL_LIBC),$(error musl's libc.so not found next to $(MUSL_GCC))) $(BINDIR)/musl-libc.so
	chmod 644 $(BINDIR)/musl-libc.so

# ── Lua 5.4 interpreter (pre-built, copy from source tree) ───────────────────
lua: $(BINDIR)
	cp /home/surendra/lua-5.4.7/src/lua $(BINDIR)/lua.elf

# ── BusyBox 1.36.1 (pre-built, copy from source tree) ────────────────────────
busybox: $(BINDIR)
	cp /home/surendra/busybox-1.36.1/busybox $(BINDIR)/busybox.elf

# ── Rebuild BusyBox from source ───────────────────────────────────────────────
busybox-rebuild:
	cd /home/surendra/busybox-1.36.1 && \
	    CC=$(MUSL_GCC) LDFLAGS="-static" make -j$(shell nproc)
	cp /home/surendra/busybox-1.36.1/busybox $(BINDIR)/busybox.elf

# ── Bash 5.2 (pre-built, copy from build dir) ────────────────────────────────
bash: $(BINDIR)
	cp /tmp/bash-5.2/bash $(BINDIR)/bash.elf

# ── Rebuild Bash from source ─────────────────────────────────────────────────
bash-rebuild:
	test -f /tmp/bash-5.2/Makefile || ( \
	    cd /tmp && wget -q https://ftp.gnu.org/gnu/bash/bash-5.2.tar.gz && \
	    tar xzf bash-5.2.tar.gz && \
	    cd /tmp/bash-5.2 && CC=$(MUSL_GCC) CFLAGS="-static -O2 -fno-stack-protector" \
	        LDFLAGS="-static" ./configure --without-bash-malloc --disable-nls \
	        --without-readline --without-curses --disable-history --host=x86_64-linux-musl )
	cd /tmp/bash-5.2 && make LDFLAGS="-static -Wl,--allow-multiple-definition" -j$(shell nproc)
	cp /tmp/bash-5.2/bash $(BINDIR)/bash.elf

# ── CPython 3.12 (pre-built, copy onto the FAT disk image) ───────────────────
# python3.elf is NOT embedded in the kernel binary — it is copied onto the
# secondary FAT disk image (../oxide_disk.img) and loaded at runtime via the
# kernel's PATH fallback (run `python3` from the shell).
../oxide_disk.img:
	$(MAKE) -C .. disk

python3: ../oxide_disk.img
	mcopy -o -i ../oxide_disk.img /tmp/Python-3.12.9/python ::/python3.elf

# ── Rebuild CPython 3.12 from source ─────────────────────────────────────────
# Produces a static musl binary with only the core interpreter and stdlib
# modules that compile cleanly without extra system libraries.
# Run once: make python3-rebuild
# Then put it on the disk image: make python3
python3-rebuild:
	test -f /tmp/Python-3.12.9/Makefile || ( \
	    cd /tmp && wget -q https://www.python.org/ftp/python/3.12.9/Python-3.12.9.tar.xz && \
	    tar xJf Python-3.12.9.tar.xz && \
	    cd /tmp/Python-3.12.9 && \
	    CC=$(MUSL_GCC) \
	    CFLAGS="-static -Os -fno-stack-protector" \
	    LDFLAGS="-static" \
	    ./configure \
	        --prefix=/tmp/Python-3.12.9-install \
	        --disable-shared \
	        --with-ensurepip=no \
	        --without-readline \
	        --without-curses \
	        --disable-test-modules \
	        --without-decimal-c-context-module )
	cd /tmp/Python-3.12.9 && make LDFLAGS="-static -Wl,--allow-multiple-definition" -j$(shell nproc) python

# ── Rust programs ─────────────────────────────────────────────────────────────
# The root certificates programs trust for https, from this machine's own list.
CA_ROOTS := oxide-net/certs/ca-roots.der
$(CA_ROOTS): oxide-net/certs/update-roots.py
	python3 $<

RUST_TARGET := $(KARCH)-unknown-none
RUST_PROGRAMS := hello_rust sh terminal ls cat ps cp mkdir pwd wget edit nc rm mv filemanager \
    echo grep wc head tail sort sleep kill touch true false forktest login passwd adduser deluser su calltest install sysmon ping \
    browser calculator pkg oci cloud wayland

rust-programs: $(BINDIR) $(CA_ROOTS)
	$(CARGO) +nightly build --release --target $(RUST_TARGET) -p hello-rust -p sh -p terminal -p coreutils -p wget -p edit -p nc -p filemanager -p install -p sysmon -p ping -p browser -p calculator -p pkg -p oci -p cloud -p wayland 2>&1
	for p in $(RUST_PROGRAMS); do cp target/$(RUST_TARGET)/release/$$p $(BINDIR)/$$p.elf || exit 1; done

clean:
	rm -rf $(BINDIR)
	$(CARGO) clean
