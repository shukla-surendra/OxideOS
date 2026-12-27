NASM      := nasm
BINDIR    := bin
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

all: $(BINDIR) $(BINS) c-programs musl-programs rust-programs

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
ARM_TESTS := $(patsubst arm-tests/%.c,$(BINDIR)/arm-tests/%.elf,$(wildcard arm-tests/*.c))

.PHONY: arm-tests
arm-tests: $(ARM_TESTS)
	@# not those of a source that is gone
	@rm -f $(filter-out $(ARM_TESTS),$(wildcard $(BINDIR)/arm-tests/*.elf))

$(BINDIR)/arm-tests/%.elf: arm-tests/%.c arm-tests/oxide.h
	@command -v $(ARM_GCC) >/dev/null || { echo "$(ARM_GCC) not found: run make setup"; exit 1; }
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

rust-programs: $(BINDIR) $(CA_ROOTS)
	$(CARGO) +nightly build --release -p hello-rust -p sh -p terminal -p coreutils -p wget -p edit -p nc -p filemanager -p install -p sysmon -p ping -p browser -p calculator -p pkg -p oci -p wayland 2>&1
	cp target/x86_64-unknown-none/release/hello_rust   $(BINDIR)/hello_rust.elf
	cp target/x86_64-unknown-none/release/sh           $(BINDIR)/sh.elf
	cp target/x86_64-unknown-none/release/terminal     $(BINDIR)/terminal.elf
	cp target/x86_64-unknown-none/release/ls           $(BINDIR)/ls.elf
	cp target/x86_64-unknown-none/release/cat          $(BINDIR)/cat.elf
	cp target/x86_64-unknown-none/release/ps           $(BINDIR)/ps.elf
	cp target/x86_64-unknown-none/release/cp           $(BINDIR)/cp.elf
	cp target/x86_64-unknown-none/release/mkdir        $(BINDIR)/mkdir.elf
	cp target/x86_64-unknown-none/release/pwd          $(BINDIR)/pwd.elf
	cp target/x86_64-unknown-none/release/wget         $(BINDIR)/wget.elf
	cp target/x86_64-unknown-none/release/edit         $(BINDIR)/edit.elf
	cp target/x86_64-unknown-none/release/nc           $(BINDIR)/nc.elf
	cp target/x86_64-unknown-none/release/rm           $(BINDIR)/rm.elf
	cp target/x86_64-unknown-none/release/mv           $(BINDIR)/mv.elf
	cp target/x86_64-unknown-none/release/filemanager  $(BINDIR)/filemanager.elf
	cp target/x86_64-unknown-none/release/echo         $(BINDIR)/echo.elf
	cp target/x86_64-unknown-none/release/grep         $(BINDIR)/grep.elf
	cp target/x86_64-unknown-none/release/wc           $(BINDIR)/wc.elf
	cp target/x86_64-unknown-none/release/head         $(BINDIR)/head.elf
	cp target/x86_64-unknown-none/release/tail         $(BINDIR)/tail.elf
	cp target/x86_64-unknown-none/release/sort         $(BINDIR)/sort.elf
	cp target/x86_64-unknown-none/release/sleep        $(BINDIR)/sleep.elf
	cp target/x86_64-unknown-none/release/kill         $(BINDIR)/kill.elf
	cp target/x86_64-unknown-none/release/touch        $(BINDIR)/touch.elf
	cp "target/x86_64-unknown-none/release/true"       $(BINDIR)/true.elf
	cp "target/x86_64-unknown-none/release/false"      $(BINDIR)/false.elf
	cp target/x86_64-unknown-none/release/forktest     $(BINDIR)/forktest.elf
	cp target/x86_64-unknown-none/release/install      $(BINDIR)/install.elf
	cp target/x86_64-unknown-none/release/sysmon       $(BINDIR)/sysmon.elf
	cp target/x86_64-unknown-none/release/ping         $(BINDIR)/ping.elf
	cp target/x86_64-unknown-none/release/browser      $(BINDIR)/browser.elf
	cp target/x86_64-unknown-none/release/calculator   $(BINDIR)/calculator.elf
	cp target/x86_64-unknown-none/release/pkg          $(BINDIR)/pkg.elf
	cp target/x86_64-unknown-none/release/oci          $(BINDIR)/oci.elf
	cp target/x86_64-unknown-none/release/wayland      $(BINDIR)/wayland.elf

clean:
	rm -rf $(BINDIR)
	$(CARGO) clean
