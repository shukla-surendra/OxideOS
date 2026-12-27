# Nuke built-in rules and variables.
MAKEFLAGS += -rR
.SUFFIXES:

# Convenience macro to reliably declare user overridable variables.
override USER_VARIABLE = $(if $(filter $(origin $(1)),default undefined),$(eval override $(1) := $(2)))

# Target architecture to build for. Default to x86_64.
$(call USER_VARIABLE,KARCH,x86_64)

# Rust target triple (mirrors kernel/Makefile) — used to locate rustdoc output.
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

# GUI=1 (default) builds the desktop; GUI=0 builds the headless kernel, whose
# userspace shell runs on the serial console. Passed through to kernel/Makefile.
# `make run-headless` sets it for you; `export GUI=0` makes it stick.
$(call USER_VARIABLE,GUI,1)
export GUI
# PROGRAM_TESTS=1, with KARCH=aarch64: a kernel that runs test programs at the start,
# in an image of its own, oxide_os-aarch64-tests.iso. See test-arm.
$(call USER_VARIABLE,PROGRAM_TESTS,0)
export PROGRAM_TESTS

# Port `make docs` serves the documentation site on.
$(call USER_VARIABLE,DOCS_PORT,8000)

# Literal comma for use inside $(call ...) arguments — a bare comma would
# split the argument list and silently drop everything after it.
override comma := ,

# Host OS, used to pick a QEMU display backend and work around a couple of
# macOS-specific quirks below. Homebrew's qemu build has no SDL backend
# (only cocoa/curses/dbus/none), so GUI targets need a different -display
# value there.
override UNAME_S := $(shell uname -s)
ifeq ($(UNAME_S),Darwin)
$(call USER_VARIABLE,DISPLAY_BACKEND,cocoa)
else
$(call USER_VARIABLE,DISPLAY_BACKEND,sdl)
endif

# Default user QEMU flags. These are appended to the QEMU command calls.
# -cpu max: expose all available CPU features so LLVM-vectorised code (fill_rect, etc.) can use SSE/AVX.
# -device qemu-xhci,id=xhci: USB 3.0 host controller
# -device usb-tablet: absolute mouse positioning (better than PS/2 relative movements)
#
# aarch64 must NOT get -cpu max: appended flags override the targets'
# -cpu cortex-a72, and Limine v9 fails its higher-half handoff on QEMU's
# `max` CPU model (TTBR1_EL1 left null → the jump to the kernel entry
# instruction-aborts into a recursive fault loop before any kernel code runs).
# The aarch64 run targets provide virtio-mmio keyboard + mouse devices, which
# the kernel's polled virtio-input driver consumes (no USB stack yet).
#
# macOS (Homebrew qemu + cocoa display) must NOT get usb-tablet/qemu-xhci:
# the tablet's first absolute-position HID report lands at (0,0) before any
# real input, and OxideOS's window manager treats it as a click — which can
# land on a menu item (e.g. Shutdown) and immediately power the guest back
# off a few seconds after boot. PS/2 relative mouse works fine without it.
ifeq ($(KARCH),aarch64)
$(call USER_VARIABLE,QEMUFLAGS,-m 2G)
else ifeq ($(UNAME_S),Darwin)
$(call USER_VARIABLE,QEMUFLAGS,-m 2G -cpu max)
else
$(call USER_VARIABLE,QEMUFLAGS,-m 2G -cpu max -device qemu-xhci$(comma)id=xhci -device usb-tablet)
endif

# Network flags: expose an RTL8139 NIC via QEMU user-mode NAT.
# The guest gets IP 10.0.2.15, gateway 10.0.2.2, DNS 10.0.2.3.
# Remove these if you don't want networking.
# SSH_PORT=2222 lets this machine, and no other, reach the guest's port 22 (docs/ssh.md).
override NETFLAGS := -netdev user,id=net0$(if $(SSH_PORT),$(comma)hostfwd=tcp:127.0.0.1:$(SSH_PORT)-:22) -device rtl8139,netdev=net0

override IMAGE_NAME  := oxide_os-$(KARCH)$(if $(filter 1,$(PROGRAM_TESTS)),-tests)
override DISK_IMAGE  := oxide_disk.img
# Size of the FAT16 disk image in 512-byte sectors (4 MB = 8192 sectors).
override DISK_SECTORS := 8192
# ext2 root disk image (2 GB; the file only takes what is in use). OxideOS mounts it at / so files persist.
override EXT2_IMAGE  := oxide_ext2.img
override EXT2_SIZE_MB := 2048
# Installable single-disk image (MBR, BIOS+UEFI bootable).
# Partition 1 (type EF, 64 MB): EFI System — Limine + kernel.
# Partition 2 (type 06, 64 MB): FAT16 data — mounted at /disk.
# Partition 3 (type 83, 63 MB): ext2 — mounted at /.
# Same layout as /bin/install (kernel/src/kernel/installer.rs). Total: 192 MB.  Guaranteed FAT16 (not FAT32) at the data partition size.
override INSTALL_IMAGE      := oxide_install.img
override INSTALL_SIZE_MB    := 192
# EFI partition: starts at LBA 2048 (1 MB), 131072 sectors = 64 MB.
override INSTALL_EFI_START  := 2048
override INSTALL_EFI_SECTORS := 131072
# Data partition: starts immediately after, 131072 sectors = 64 MB.
override INSTALL_DATA_START := 133120
override INSTALL_DATA_SECTORS := 131072
# Root partition: the rest of the disk, 129024 sectors = 63 MB.
override INSTALL_ROOT_START := 264192
override INSTALL_ROOT_SECTORS := 129024
# Byte offsets for mtools (sectors * 512).
# EFI  : 2048   * 512 = 1 048 576  = 1 MB
# Data : 133120 * 512 = 68 157 440 = 65 MB
override INSTALL_EFI_OFFSET  := 1M
override INSTALL_DATA_OFFSET := 65M

# Install all build/run dependencies (Rust nightly, QEMU, cross toolchains, ...)
# on a fresh Ubuntu/Debian system. Run this once before the first `make`.
.PHONY: setup
setup:
	bash install_dep.sh

.PHONY: all
all: $(IMAGE_NAME).iso

.PHONY: all-hdd
all-hdd: $(IMAGE_NAME).hdd

# Create a blank FAT16 disk image for persistent storage.
# Requires dosfstools (mkfs.fat).  Run once; it is not rebuilt automatically.
.PHONY: disk
disk: $(DISK_IMAGE)

# mkfs.fat -F 16 -s 1: force FAT16 with 512-byte clusters (8192 clusters at
# 4 MB — comfortably above the 4085-cluster FAT16 minimum).  mformat's -F
# flag produced FAT32, which the kernel's FAT16 driver cannot mount.
$(DISK_IMAGE):
	dd if=/dev/zero bs=512 count=$(DISK_SECTORS) of=$(DISK_IMAGE)
	mkfs.fat -F 16 -s 1 -n OXIDEDISK $(DISK_IMAGE)

# mke2fs: Homebrew's e2fsprogs is keg-only, so also look outside PATH.
MKE2FS = $(shell PATH="$$PATH:/usr/sbin:/sbin:/opt/homebrew/opt/e2fsprogs/sbin:/usr/local/opt/e2fsprogs/sbin" command -v mke2fs)

# Create the ext2 root disk: the filesystem OxideOS mounts at /, where files
# survive a reboot. The run targets create it on first use and never overwrite
# it; `make clean-ext2` deletes it, and your files with it.
.PHONY: ext2-disk
ext2-disk: $(EXT2_IMAGE)

$(EXT2_IMAGE) smoke-root.img:
	@test -n "$(MKE2FS)" || { echo "mke2fs not found: install e2fsprogs (apt/brew install e2fsprogs)"; exit 1; }
	dd if=/dev/zero bs=1048576 count=0 seek=$(EXT2_SIZE_MB) of=$@.tmp
	$(MKE2FS) -q -t ext2 -b 4096 -L OXIDEEXT2 $@.tmp
	mv $@.tmp $@

# What the run targets depend on: the root disk if it can be made, otherwise a
# warning. Without it OxideOS still boots, with / in RAM.
.PHONY: root-disk
root-disk:
	@test -f $(EXT2_IMAGE) || $(MAKE) ext2-disk || \
		echo "WARNING: no root disk; files will be lost when OxideOS shuts down."

# ── Installable disk image ─────────────────────────────────────────────────
# Creates a single 192 MB bootable disk image with three MBR partitions:
#   Partition 1 (EF): EFI System — Limine bootloader + kernel (64 MB)
#   Partition 2 (06): FAT16 data — /disk                        (64 MB)
#   Partition 3 (83): ext2 root — /                             (63 MB)
# The image can be written to a USB drive or hard disk with install.sh.
# Requires: python3, mtools (mformat/mmd/mcopy), mke2fs.
.PHONY: install-image
install-image: limine/limine kernel
	@test -n "$(MKE2FS)" || { echo "mke2fs not found: install e2fsprogs (apt/brew install e2fsprogs)"; exit 1; }
	# Blank image
	dd if=/dev/zero bs=1048576 count=$(INSTALL_SIZE_MB) of=$(INSTALL_IMAGE)
	# MBR partition table
	python3 tools/write-mbr.py $(INSTALL_IMAGE) \
		ef:$(INSTALL_EFI_START):$(INSTALL_EFI_SECTORS) \
		06:$(INSTALL_DATA_START):$(INSTALL_DATA_SECTORS) \
		83:$(INSTALL_ROOT_START):$(INSTALL_ROOT_SECTORS)
	# Install Limine BIOS boot code into the MBR
	./limine/limine bios-install $(INSTALL_IMAGE)
	# Format EFI partition (FAT for UEFI)
	mformat -i $(INSTALL_IMAGE)@@$(INSTALL_EFI_OFFSET) -T $(INSTALL_EFI_SECTORS) -h 255 -s 63 -c 1 -F -v OXIDEEFI ::
	# Copy boot files into EFI partition
	mmd -i $(INSTALL_IMAGE)@@$(INSTALL_EFI_OFFSET) ::/EFI ::/EFI/BOOT ::/boot ::/boot/limine
	mcopy -i $(INSTALL_IMAGE)@@$(INSTALL_EFI_OFFSET) limine/BOOTX64.EFI  ::/EFI/BOOT/
	mcopy -i $(INSTALL_IMAGE)@@$(INSTALL_EFI_OFFSET) limine/BOOTIA32.EFI ::/EFI/BOOT/
	mcopy -i $(INSTALL_IMAGE)@@$(INSTALL_EFI_OFFSET) limine/limine-bios.sys  ::/boot/limine/
	mcopy -i $(INSTALL_IMAGE)@@$(INSTALL_EFI_OFFSET) limine/limine-bios-cd.bin ::/boot/limine/
	mcopy -i $(INSTALL_IMAGE)@@$(INSTALL_EFI_OFFSET) limine/limine-uefi-cd.bin ::/boot/limine/
	mcopy -i $(INSTALL_IMAGE)@@$(INSTALL_EFI_OFFSET) limine.conf          ::/boot/limine/
	mcopy -i $(INSTALL_IMAGE)@@$(INSTALL_EFI_OFFSET) kernel/kernel        ::/boot/
	# Format FAT16 data partition (no -F flag so mformat picks FAT16 for 64 MB)
	mformat -i $(INSTALL_IMAGE)@@$(INSTALL_DATA_OFFSET) -T $(INSTALL_DATA_SECTORS) -h 255 -s 63 -c 4 -v OXIDEDATA ::
	# Format the ext2 root partition (size in KB)
	$(MKE2FS) -q -F -t ext2 -b 4096 -L OXIDEROOT \
		-E offset=$$(($(INSTALL_ROOT_START) * 512)) $(INSTALL_IMAGE) $$(($(INSTALL_ROOT_SECTORS) / 2))k
	@echo ""
	@echo "✓  $(INSTALL_IMAGE) ready ($(INSTALL_SIZE_MB) MB)"
	@echo "   Boot from USB:  sudo ./install.sh /dev/sdX"
	@echo "   Test in QEMU:   make run-install-x86_64"

# UEFI boot from the install image (SDL window, same flags as run-gui-x86_64)
.PHONY: run-install-x86_64
run-install-x86_64: ovmf/ovmf-code-$(KARCH).fd ovmf/ovmf-vars-$(KARCH).fd
	@test -f $(INSTALL_IMAGE) || (echo "Run 'make install-image' first."; exit 1)
	qemu-system-$(KARCH) \
		-M q35 \
		-serial stdio \
		-drive if=pflash,unit=0,format=raw,file=ovmf/ovmf-code-$(KARCH).fd,readonly=on \
		-drive if=pflash,unit=1,format=raw,file=ovmf/ovmf-vars-$(KARCH).fd \
		-device piix3-ide,id=ata $(call q35_disk,$(INSTALL_IMAGE),installdisk,ata.0,0) \
		-display $(DISPLAY_BACKEND) \
		$(NETFLAGS) \
		$(QEMUFLAGS)

# BIOS boot from the install image (serial output, no GUI display)
.PHONY: run-install-bios
run-install-bios:
	@test -f $(INSTALL_IMAGE) || (echo "Run 'make install-image' first."; exit 1)
	qemu-system-$(KARCH) \
		-M pc \
		-serial stdio \
		-drive file=$(INSTALL_IMAGE),format=raw,if=ide,index=0 \
		$(NETFLAGS) \
		$(QEMUFLAGS)

# Convert the raw install image to VirtualBox VDI format.
# Usage: make install-vdi
# Then in VirtualBox: New VM → Use existing VDI → select oxide_install.vdi
.PHONY: install-vdi
install-vdi: install-image
	VBoxManage convertfromraw $(INSTALL_IMAGE) oxide_install.vdi --format VDI
	@echo ""
	@echo "✓  oxide_install.vdi ready"
	@echo "   In VirtualBox: New VM → skip ISO → 'Use an existing virtual hard disk' → oxide_install.vdi"

.PHONY: clean-install
clean-install:
	rm -f $(INSTALL_IMAGE) oxide_install.vdi

# A VM for VMware Fusion on an Apple Silicon Mac, which only runs ARM guests.
# Running it again puts the new build in the VM and keeps the VM's files, which
# are on a 2 GB ext2 disk (files-flat.vmdk is a plain disk image).
# Usage: make vmware && open oxide_os.vmwarevm
VMWARE_VM := oxide_os.vmwarevm
# Fusion makes the VM window as wide as the guest's screen, so 1920 runs off a
# MacBook display; under 760 high cuts off the Activities menu. Bigger monitor: make vmware VMWARE_RESOLUTION=1920x1080
VMWARE_RESOLUTION ?= 1280x800
.PHONY: vmware
vmware:
	@if ls $(VMWARE_VM)/*.vmss >/dev/null 2>&1; then \
		echo "The VM is suspended (closing its window does that) and would resume the old build."; \
		echo "Open it, choose Activities > Shut Down, then run this again."; \
		exit 1; \
	fi
	@test -n "$(MKE2FS)" || { echo "mke2fs not found: install e2fsprogs (brew install e2fsprogs)"; exit 1; }
	$(MAKE) KARCH=aarch64 oxide_os-aarch64.iso RESOLUTION=$(VMWARE_RESOLUTION)
	mkdir -p $(VMWARE_VM)
	cp oxide_os-aarch64.iso $(VMWARE_VM)/oxide_os.iso
	test -f $(VMWARE_VM)/oxide_os.vmx || cp tools/vmware-arm.vmx $(VMWARE_VM)/oxide_os.vmx
	@# VMs made before there was a disk, or a network card
	grep -q '^sata0:0\.' $(VMWARE_VM)/oxide_os.vmx || grep '^sata0:0\.' tools/vmware-arm.vmx >> $(VMWARE_VM)/oxide_os.vmx
	grep -q '^ethernet0\.' $(VMWARE_VM)/oxide_os.vmx || grep '^ethernet0\.' tools/vmware-arm.vmx >> $(VMWARE_VM)/oxide_os.vmx
	@if [ ! -f $(VMWARE_VM)/files-flat.vmdk ]; then \
		set -e; echo "Creating the VM's disk"; \
		dd if=/dev/zero of=$(VMWARE_VM)/files.tmp bs=1048576 count=0 seek=$(EXT2_SIZE_MB) 2>/dev/null; \
		$(MKE2FS) -q -F -t ext2 -b 4096 -L OXIDEROOT $(VMWARE_VM)/files.tmp; \
		cp tools/vmware-files.vmdk $(VMWARE_VM)/files.vmdk; \
		mv $(VMWARE_VM)/files.tmp $(VMWARE_VM)/files-flat.vmdk; \
	fi
	@echo "✓  Open it with:  open $(VMWARE_VM)"

# A VM for VMware Workstation, Player or Fusion on an Intel or AMD computer. Copy the
# folder there and open oxide_os.vmx. Again: a new build comes in, the VM's 2 GB disk stays.
VMWARE_X86_VM := oxide_os-x86.vmwarevm
.PHONY: vmware-x86
vmware-x86:
	@if ls $(VMWARE_X86_VM)/*.vmss >/dev/null 2>&1; then \
		echo "The VM is suspended and would resume the old build. Shut it down, then run this again."; \
		exit 1; \
	fi
	@test -n "$(MKE2FS)" || { echo "mke2fs not found: install e2fsprogs (brew install e2fsprogs)"; exit 1; }
	$(MAKE) KARCH=x86_64 oxide_os-x86_64.iso
	mkdir -p $(VMWARE_X86_VM)
	cp oxide_os-x86_64.iso $(VMWARE_X86_VM)/oxide_os.iso
	test -f $(VMWARE_X86_VM)/oxide_os.vmx || cp tools/vmware-x86.vmx $(VMWARE_X86_VM)/oxide_os.vmx
	@if [ ! -f $(VMWARE_X86_VM)/files.vmdk ]; then \
		set -e; echo "Creating the VM's disk"; \
		dd if=/dev/zero of=$(VMWARE_X86_VM)/files.tmp bs=1048576 count=0 seek=$(EXT2_SIZE_MB) 2>/dev/null; \
		$(MKE2FS) -q -F -t ext2 -b 4096 -L OXIDEROOT $(VMWARE_X86_VM)/files.tmp; \
		qemu-img convert -f raw -O vmdk -o subformat=monolithicSparse,adapter_type=ide $(VMWARE_X86_VM)/files.tmp $(VMWARE_X86_VM)/files.vmdk; \
		rm $(VMWARE_X86_VM)/files.tmp; \
	fi
	@echo "✓  Copy $(VMWARE_X86_VM) to an Intel or AMD computer and open oxide_os.vmx in VMware"

# MODE selects the QEMU launch style for `make run`.
# Options: gui (default), headless, bios, uefi, kvm, hdd, hdd-bios
# Example: make run MODE=bios
$(call USER_VARIABLE,MODE,gui)

.PHONY: run
ifeq ($(MODE),headless)
run: run-headless
else ifeq ($(MODE),bios)
run: run-bios
else ifeq ($(MODE),hdd-bios)
run: run-hdd-bios
else ifeq ($(MODE),kvm)
run: run-kvm-$(KARCH)
else ifeq ($(MODE),hdd)
run: run-hdd-$(KARCH)
else ifeq ($(MODE),uefi)
run: run-$(KARCH)
else
run: run-gui-$(KARCH)
endif

.PHONY: run-gui
run-gui: run-gui-$(KARCH)

# run-headless: build without the desktop (GUI=0) and boot with no display
# window. The shell runs on the serial console in this terminal.
# Ctrl+C goes to the guest; quit QEMU with Ctrl+A then X.
.PHONY: run-headless
run-headless:
	$(MAKE) run-headless-$(KARCH) GUI=0

# smoke-headless: build the GUI=0 ISO, boot it in QEMU (BIOS, no firmware
# download needed) and drive the serial shell: run a command, Ctrl+C a running
# program, exit and check the shell respawns. Fails on any kernel panic.
# Overwrites $(IMAGE_NAME).iso with the headless build. x86_64 only for now:
# it needs a BIOS. For the ARM kernel there is test-arm.
.PHONY: smoke-headless
smoke-headless:
	$(MAKE) $(IMAGE_NAME).iso GUI=0
	python3 tools/smoke-headless.py $(IMAGE_NAME).iso --log smoke-headless.log

# smoke-persist: write files to an ext2 root, kill QEMU, boot the same disk
# again and read them back, then have e2fsck check what the kernel wrote.
# Uses a scratch image, never your oxide_ext2.img.
.PHONY: smoke-persist
smoke-persist:
	$(MAKE) $(IMAGE_NAME).iso GUI=0
	rm -f smoke-root.img
	$(MAKE) smoke-root.img
	python3 tools/smoke-headless.py $(IMAGE_NAME).iso --log smoke-persist.log --root-disk smoke-root.img
	$(dir $(MKE2FS))e2fsck -fn smoke-root.img
	rm -f smoke-root.img

# test-arm: build the ARM kernel with its test programs and run it on emulated CPUs
# and, on an Apple Silicon Mac, on the real one, all at the same time, each with a
# new disk that is looked at afterwards. GUI=0 tests the kernel without the desktop.
# The image, oxide_os-aarch64-tests.iso, does the same in VMware Fusion.
.PHONY: test-arm
test-arm:
	@test -n "$(MKE2FS)" || { echo "mke2fs not found: install e2fsprogs (apt/brew install e2fsprogs)"; exit 1; }
	$(MAKE) KARCH=aarch64 PROGRAM_TESTS=1 ovmf/ovmf-code-aarch64.fd ovmf/ovmf-vars-aarch64.fd oxide_os-aarch64-tests.iso
	python3 tools/test-arm.py oxide_os-aarch64-tests.iso --e2fsprogs $(dir $(MKE2FS))

.PHONY: run-hdd
run-hdd: run-hdd-$(KARCH)

# ATA disk flags. Each disk is attached only if its image exists; the check
# runs when the recipe does, because root-disk may just have created it.
comma      := ,
image_exists = $(shell test -f $(1) && echo y)
# -M pc has the legacy IDE ports the kernel's ATA driver uses. q35 doesn't
# (if=ide there means AHCI), so its disks go on an added PIIX3 controller.
DISK_FLAG  = $(if $(call image_exists,$(DISK_IMAGE)),-drive file=$(DISK_IMAGE)$(comma)format=raw$(comma)if=ide$(comma)index=0)
EXT2_FLAG  = $(if $(call image_exists,$(EXT2_IMAGE)),-drive file=$(EXT2_IMAGE)$(comma)format=raw$(comma)if=ide$(comma)index=3)
q35_disk   = $(if $(call image_exists,$(1)),-drive file=$(1)$(comma)format=raw$(comma)if=none$(comma)id=$(2) -device ide-hd$(comma)drive=$(2)$(comma)bus=$(3)$(comma)unit=$(4))
Q35_DISKS  = -device piix3-ide$(comma)id=ata $(call q35_disk,$(DISK_IMAGE),fatdisk,ata.0,0) $(call q35_disk,$(EXT2_IMAGE),rootdisk,ata.1,1)
# Same disk image on the virt machine, as a virtio-mmio block device (the
# aarch64 kernel's polled virtio-blk driver picks it up; run `make disk` once
# to create it).
VBLK_FLAG  := $(if $(wildcard $(DISK_IMAGE)),-drive if=none$(comma)file=$(DISK_IMAGE)$(comma)format=raw$(comma)id=vblk0 -device virtio-blk-device$(comma)drive=vblk0)

# The card of VMware Fusion.
VNET_FLAG  := -netdev user$(comma)id=net0 -device e1000e$(comma)netdev=net0

.PHONY: run-x86_64
run-x86_64: root-disk ovmf/ovmf-code-$(KARCH).fd ovmf/ovmf-vars-$(KARCH).fd $(IMAGE_NAME).iso
	qemu-system-$(KARCH) \
		-M q35 \
		-serial stdio \
		-drive if=pflash,unit=0,format=raw,file=ovmf/ovmf-code-$(KARCH).fd,readonly=on \
		-drive if=pflash,unit=1,format=raw,file=ovmf/ovmf-vars-$(KARCH).fd \
		-cdrom $(IMAGE_NAME).iso \
		$(Q35_DISKS) \
		$(NETFLAGS) \
		$(QEMUFLAGS)

# run-gui: SDL display gives the best PS/2 mouse experience.
# Mouse is grabbed on first click inside the window; release with Ctrl+Alt+G.
# If SDL is unavailable, fall back to: -display gtk,grab-on-hover=on,show-tabs=off
.PHONY: run-gui-x86_64
run-gui-x86_64: root-disk ovmf/ovmf-code-$(KARCH).fd ovmf/ovmf-vars-$(KARCH).fd $(IMAGE_NAME).iso
	qemu-system-$(KARCH) \
		-M q35 \
		-serial stdio \
		-drive if=pflash,unit=0,format=raw,file=ovmf/ovmf-code-$(KARCH).fd,readonly=on \
		-drive if=pflash,unit=1,format=raw,file=ovmf/ovmf-vars-$(KARCH).fd \
		-cdrom $(IMAGE_NAME).iso \
		$(Q35_DISKS) \
		-display $(DISPLAY_BACKEND) \
		$(NETFLAGS) \
		$(QEMUFLAGS)

# run-gui-disk / run-disk: like run-gui but ensures oxide_disk.img exists first.
# Use this when the kernel reports "no disk" — the disk image was not present.
.PHONY: run-gui-disk
run-gui-disk: root-disk disk ovmf/ovmf-code-$(KARCH).fd ovmf/ovmf-vars-$(KARCH).fd $(IMAGE_NAME).iso
	qemu-system-$(KARCH) \
		-M q35 \
		-serial stdio \
		-drive if=pflash,unit=0,format=raw,file=ovmf/ovmf-code-$(KARCH).fd,readonly=on \
		-drive if=pflash,unit=1,format=raw,file=ovmf/ovmf-vars-$(KARCH).fd \
		-cdrom $(IMAGE_NAME).iso \
		$(Q35_DISKS) \
		-display $(DISPLAY_BACKEND) \
		$(NETFLAGS) \
		$(QEMUFLAGS)

.PHONY: run-disk
run-disk: run-gui-disk

# run-bios-disk: BIOS variant with disk image always present.
.PHONY: run-bios-disk
run-bios-disk: root-disk disk $(IMAGE_NAME).iso
	qemu-system-$(KARCH) \
		-M pc \
		-serial stdio \
		-cdrom $(IMAGE_NAME).iso \
		-boot d \
		$(DISK_FLAG) \
		$(EXT2_FLAG) \
		$(NETFLAGS) \
		$(QEMUFLAGS)

# KVM-accelerated run (much faster; requires nested virtualisation enabled in WSL2).
# Enable with: echo "[wsl2]" >> ~/.wslconfig && echo "nestedVirtualization=true" >> ~/.wslconfig
.PHONY: run-kvm-x86_64
run-kvm-x86_64: root-disk ovmf/ovmf-code-$(KARCH).fd ovmf/ovmf-vars-$(KARCH).fd $(IMAGE_NAME).iso
	qemu-system-$(KARCH) \
		-M q35,accel=kvm \
		-cpu host \
		-serial stdio \
		-drive if=pflash,unit=0,format=raw,file=ovmf/ovmf-code-$(KARCH).fd,readonly=on \
		-drive if=pflash,unit=1,format=raw,file=ovmf/ovmf-vars-$(KARCH).fd \
		-cdrom $(IMAGE_NAME).iso \
		$(Q35_DISKS) \
		-display gtk,grab-on-hover=on,show-tabs=off \
		$(NETFLAGS) \
		-m 2G

.PHONY: run-headless-x86_64
run-headless-x86_64: root-disk ovmf/ovmf-code-$(KARCH).fd ovmf/ovmf-vars-$(KARCH).fd $(IMAGE_NAME).iso
	qemu-system-$(KARCH) \
		-M q35 \
		-serial mon:stdio \
		-display none \
		-drive if=pflash,unit=0,format=raw,file=ovmf/ovmf-code-$(KARCH).fd,readonly=on \
		-drive if=pflash,unit=1,format=raw,file=ovmf/ovmf-vars-$(KARCH).fd \
		-cdrom $(IMAGE_NAME).iso \
		$(Q35_DISKS) \
		$(NETFLAGS) \
		$(QEMUFLAGS)

.PHONY: run-hdd-x86_64
run-hdd-x86_64: ovmf/ovmf-code-$(KARCH).fd ovmf/ovmf-vars-$(KARCH).fd $(IMAGE_NAME).hdd
	qemu-system-$(KARCH) \
		-M q35 \
		-serial stdio \
		-drive if=pflash,unit=0,format=raw,file=ovmf/ovmf-code-$(KARCH).fd,readonly=on \
		-drive if=pflash,unit=1,format=raw,file=ovmf/ovmf-vars-$(KARCH).fd \
		-hda $(IMAGE_NAME).hdd \
		$(QEMUFLAGS)

.PHONY: run-aarch64
run-aarch64: ovmf/ovmf-code-$(KARCH).fd ovmf/ovmf-vars-$(KARCH).fd $(IMAGE_NAME).iso
	qemu-system-$(KARCH) \
		-M virt,gic-version=2 \
		-cpu cortex-a72 \
		-serial stdio \
		-device ramfb \
		-device virtio-keyboard-device \
		-device virtio-mouse-device \
		-drive if=pflash,unit=0,format=raw,file=ovmf/ovmf-code-$(KARCH).fd,readonly=on \
		-drive if=pflash,unit=1,format=raw,file=ovmf/ovmf-vars-$(KARCH).fd \
		-cdrom $(IMAGE_NAME).iso \
		$(VBLK_FLAG) \
		$(VNET_FLAG) \
		$(QEMUFLAGS)

# GUI variant (default `make run` MODE): same machine with an SDL window.
.PHONY: run-gui-aarch64
run-gui-aarch64: ovmf/ovmf-code-$(KARCH).fd ovmf/ovmf-vars-$(KARCH).fd $(IMAGE_NAME).iso
	qemu-system-$(KARCH) \
		-M virt,gic-version=2 \
		-cpu cortex-a72 \
		-serial stdio \
		-device ramfb \
		-device virtio-keyboard-device \
		-device virtio-mouse-device \
		-drive if=pflash,unit=0,format=raw,file=ovmf/ovmf-code-$(KARCH).fd,readonly=on \
		-drive if=pflash,unit=1,format=raw,file=ovmf/ovmf-vars-$(KARCH).fd \
		-cdrom $(IMAGE_NAME).iso \
		-display $(DISPLAY_BACKEND) \
		$(VBLK_FLAG) \
		$(VNET_FLAG) \
		$(QEMUFLAGS)

# On the CPU of an Apple Silicon Mac instead of an emulated one: fast, and it finds
# mistakes with caches that an emulated CPU hides. Usage: make KARCH=aarch64 run-aarch64-native
.PHONY: run-aarch64-native
run-aarch64-native: ovmf/ovmf-code-$(KARCH).fd ovmf/ovmf-vars-$(KARCH).fd $(IMAGE_NAME).iso
	qemu-system-$(KARCH) \
		-M virt,gic-version=3 \
		-accel hvf \
		-cpu host \
		-serial stdio \
		-device ramfb \
		-device virtio-keyboard-device \
		-device virtio-mouse-device \
		-drive if=pflash,unit=0,format=raw,file=ovmf/ovmf-code-$(KARCH).fd,readonly=on \
		-drive if=pflash,unit=1,format=raw,file=ovmf/ovmf-vars-$(KARCH).fd \
		-cdrom $(IMAGE_NAME).iso \
		-display $(DISPLAY_BACKEND) \
		$(VBLK_FLAG) \
		$(VNET_FLAG) \
		$(QEMUFLAGS)

.PHONY: run-headless-aarch64
run-headless-aarch64: ovmf/ovmf-code-$(KARCH).fd ovmf/ovmf-vars-$(KARCH).fd $(IMAGE_NAME).iso
	qemu-system-$(KARCH) \
		-M virt,gic-version=2 \
		-cpu cortex-a72 \
		-serial mon:stdio \
		-display none \
		-drive if=pflash,unit=0,format=raw,file=ovmf/ovmf-code-$(KARCH).fd,readonly=on \
		-drive if=pflash,unit=1,format=raw,file=ovmf/ovmf-vars-$(KARCH).fd \
		-cdrom $(IMAGE_NAME).iso \
		$(VBLK_FLAG) \
		$(VNET_FLAG) \
		$(QEMUFLAGS)

.PHONY: run-hdd-aarch64
run-hdd-aarch64: ovmf/ovmf-code-$(KARCH).fd ovmf/ovmf-vars-$(KARCH).fd $(IMAGE_NAME).hdd
	qemu-system-$(KARCH) \
		-M virt,gic-version=2 \
		-cpu cortex-a72 \
		-device ramfb \
		-device virtio-keyboard-device \
		-device virtio-mouse-device \
		-drive if=pflash,unit=0,format=raw,file=ovmf/ovmf-code-$(KARCH).fd,readonly=on \
		-drive if=pflash,unit=1,format=raw,file=ovmf/ovmf-vars-$(KARCH).fd \
		-hda $(IMAGE_NAME).hdd \
		$(VBLK_FLAG) \
		$(VNET_FLAG) \
		$(QEMUFLAGS)

.PHONY: run-riscv64
run-riscv64: ovmf/ovmf-code-$(KARCH).fd ovmf/ovmf-vars-$(KARCH).fd $(IMAGE_NAME).iso
	qemu-system-$(KARCH) \
		-M virt,gic-version=2 \
		-cpu rv64 \
		-device ramfb \
		-device virtio-keyboard-device \
		-device virtio-mouse-device \
		-drive if=pflash,unit=0,format=raw,file=ovmf/ovmf-code-$(KARCH).fd,readonly=on \
		-drive if=pflash,unit=1,format=raw,file=ovmf/ovmf-vars-$(KARCH).fd \
		-cdrom $(IMAGE_NAME).iso \
		$(QEMUFLAGS)

.PHONY: run-hdd-riscv64
run-hdd-riscv64: ovmf/ovmf-code-$(KARCH).fd ovmf/ovmf-vars-$(KARCH).fd $(IMAGE_NAME).hdd
	qemu-system-$(KARCH) \
		-M virt,gic-version=2 \
		-cpu rv64 \
		-device ramfb \
		-device virtio-keyboard-device \
		-device virtio-mouse-device \
		-drive if=pflash,unit=0,format=raw,file=ovmf/ovmf-code-$(KARCH).fd,readonly=on \
		-drive if=pflash,unit=1,format=raw,file=ovmf/ovmf-vars-$(KARCH).fd \
		-hda $(IMAGE_NAME).hdd \
		$(QEMUFLAGS)

.PHONY: run-loongarch64
run-loongarch64: ovmf/ovmf-code-$(KARCH).fd ovmf/ovmf-vars-$(KARCH).fd $(IMAGE_NAME).iso
	qemu-system-$(KARCH) \
		-M virt,gic-version=2 \
		-cpu la464 \
		-device ramfb \
		-device virtio-keyboard-device \
		-device virtio-mouse-device \
		-drive if=pflash,unit=0,format=raw,file=ovmf/ovmf-code-$(KARCH).fd,readonly=on \
		-drive if=pflash,unit=1,format=raw,file=ovmf/ovmf-vars-$(KARCH).fd \
		-cdrom $(IMAGE_NAME).iso \
		$(QEMUFLAGS)

.PHONY: run-hdd-loongarch64
run-hdd-loongarch64: ovmf/ovmf-code-$(KARCH).fd ovmf/ovmf-vars-$(KARCH).fd $(IMAGE_NAME).hdd
	qemu-system-$(KARCH) \
		-M virt,gic-version=2 \
		-cpu la464 \
		-device ramfb \
		-device virtio-keyboard-device \
		-device virtio-mouse-device \
		-drive if=pflash,unit=0,format=raw,file=ovmf/ovmf-code-$(KARCH).fd,readonly=on \
		-drive if=pflash,unit=1,format=raw,file=ovmf/ovmf-vars-$(KARCH).fd \
		-hda $(IMAGE_NAME).hdd \
		$(QEMUFLAGS)


# run-bios: uses -M pc (440FX + PIIX4) which maps legacy IDE to 0x1F0.
# q35 + OVMF puts the IDE controller in native PCI mode so 0x1F0 floats (0xFF).
.PHONY: run-bios
run-bios: root-disk $(IMAGE_NAME).iso
	qemu-system-$(KARCH) \
		-M pc \
		-serial stdio \
		-cdrom $(IMAGE_NAME).iso \
		-boot d \
		$(DISK_FLAG) \
		$(EXT2_FLAG) \
		$(NETFLAGS) \
		$(QEMUFLAGS)

.PHONY: run-hdd-bios
run-hdd-bios: $(IMAGE_NAME).hdd
	qemu-system-$(KARCH) \
		-M q35 \
		-hda $(IMAGE_NAME).hdd \
		$(QEMUFLAGS)

# osdev0/edk2-ovmf-nightly no longer publishes standalone ovmf-code-*.fd /
# ovmf-vars-*.fd release assets — only a combined edk2-ovmf.tar.gz/.tar.xz
# archive (containing edk2-ovmf/ovmf-{code,vars}-<arch>.fd). `curl -f` makes
# a failed/missing-asset fetch fail the build loudly instead of silently
# writing a 404 error page as if it were the firmware file.
ovmf/ovmf-code-$(KARCH).fd:
	mkdir -p ovmf
	curl -fL -o /tmp/edk2-ovmf-$(KARCH).tar.gz https://github.com/osdev0/edk2-ovmf-nightly/releases/latest/download/edk2-ovmf.tar.gz
	tar -xzf /tmp/edk2-ovmf-$(KARCH).tar.gz -C ovmf --strip-components=1 edk2-ovmf/ovmf-code-$(KARCH).fd
	rm -f /tmp/edk2-ovmf-$(KARCH).tar.gz
	case "$(KARCH)" in \
		aarch64) dd if=/dev/zero of=$@ bs=1 count=0 seek=67108864 2>/dev/null;; \
		loongarch64) dd if=/dev/zero of=$@ bs=1 count=0 seek=5242880 2>/dev/null;; \
		riscv64) dd if=/dev/zero of=$@ bs=1 count=0 seek=33554432 2>/dev/null;; \
	esac

ovmf/ovmf-vars-$(KARCH).fd:
	mkdir -p ovmf
	curl -fL -o /tmp/edk2-ovmf-$(KARCH).tar.gz https://github.com/osdev0/edk2-ovmf-nightly/releases/latest/download/edk2-ovmf.tar.gz
	tar -xzf /tmp/edk2-ovmf-$(KARCH).tar.gz -C ovmf --strip-components=1 edk2-ovmf/ovmf-vars-$(KARCH).fd
	rm -f /tmp/edk2-ovmf-$(KARCH).tar.gz
	case "$(KARCH)" in \
		aarch64) dd if=/dev/zero of=$@ bs=1 count=0 seek=67108864 2>/dev/null;; \
		loongarch64) dd if=/dev/zero of=$@ bs=1 count=0 seek=5242880 2>/dev/null;; \
		riscv64) dd if=/dev/zero of=$@ bs=1 count=0 seek=33554432 2>/dev/null;; \
	esac

limine/limine:
	rm -rf limine
	git clone https://github.com/limine-bootloader/limine.git --branch=v9.x-binary --depth=1
	$(MAKE) -C limine

.PHONY: userspace
userspace:
	$(MAKE) -C userspace KARCH=$(KARCH)

# The NetSurf web browser: fetched, built and then embedded by the next kernel
# build. Optional, because it downloads sources and needs a musl cross compiler.
.PHONY: netsurf
netsurf:
	userspace/netsurf/build.sh

.PHONY: kernel
kernel: userspace
ifeq ($(PROGRAM_TESTS),1)
	$(MAKE) -C userspace arm-tests
endif
	$(MAKE) -C kernel

$(IMAGE_NAME).iso: limine/limine kernel
	rm -rf iso_root
	mkdir -p iso_root/boot
	cp -v kernel/kernel iso_root/boot/
	mkdir -p iso_root/boot/limine
	cp -v limine.conf iso_root/boot/limine/
ifneq ($(RESOLUTION),)
	sed 's/^\( *resolution:\).*/\1 $(RESOLUTION)/' limine.conf > iso_root/boot/limine/limine.conf
endif
	mkdir -p iso_root/EFI/BOOT
ifeq ($(KARCH),x86_64)
	cp -v limine/limine-bios.sys limine/limine-bios-cd.bin limine/limine-uefi-cd.bin iso_root/boot/limine/
	cp -v limine/BOOTX64.EFI iso_root/EFI/BOOT/
	cp -v limine/BOOTIA32.EFI iso_root/EFI/BOOT/
	xorriso -as mkisofs -b boot/limine/limine-bios-cd.bin \
		-no-emul-boot -boot-load-size 4 -boot-info-table \
		--efi-boot boot/limine/limine-uefi-cd.bin \
		-efi-boot-part --efi-boot-image --protective-msdos-label \
		iso_root -o $(IMAGE_NAME).iso
	./limine/limine bios-install $(IMAGE_NAME).iso
endif
ifeq ($(KARCH),aarch64)
	cp -v limine/limine-uefi-cd.bin iso_root/boot/limine/
	cp -v limine/BOOTAA64.EFI iso_root/EFI/BOOT/
	xorriso -as mkisofs \
		--efi-boot boot/limine/limine-uefi-cd.bin \
		-efi-boot-part --efi-boot-image --protective-msdos-label \
		iso_root -o $(IMAGE_NAME).iso
endif
ifeq ($(KARCH),riscv64)
	cp -v limine/limine-uefi-cd.bin iso_root/boot/limine/
	cp -v limine/BOOTRISCV64.EFI iso_root/EFI/BOOT/
	xorriso -as mkisofs \
		--efi-boot boot/limine/limine-uefi-cd.bin \
		-efi-boot-part --efi-boot-image --protective-msdos-label \
		iso_root -o $(IMAGE_NAME).iso
endif
ifeq ($(KARCH),loongarch64)
	cp -v limine/limine-uefi-cd.bin iso_root/boot/limine/
	cp -v limine/BOOTLOONGARCH64.EFI iso_root/EFI/BOOT/
	xorriso -as mkisofs \
		--efi-boot boot/limine/limine-uefi-cd.bin \
		-efi-boot-part --efi-boot-image --protective-msdos-label \
		iso_root -o $(IMAGE_NAME).iso
endif
	rm -rf iso_root

$(IMAGE_NAME).hdd: limine/limine kernel
	rm -f $(IMAGE_NAME).hdd
	dd if=/dev/zero bs=1M count=0 seek=64 of=$(IMAGE_NAME).hdd
	sgdisk $(IMAGE_NAME).hdd -n 1:2048 -t 1:ef00
ifeq ($(KARCH),x86_64)
	./limine/limine bios-install $(IMAGE_NAME).hdd
endif
	mformat -i $(IMAGE_NAME).hdd@@1M
	mmd -i $(IMAGE_NAME).hdd@@1M ::/EFI ::/EFI/BOOT ::/boot ::/boot/limine
	mcopy -i $(IMAGE_NAME).hdd@@1M kernel/bin-$(KARCH)/kernel ::/boot
	mcopy -i $(IMAGE_NAME).hdd@@1M limine.conf ::/boot/limine
ifeq ($(KARCH),x86_64)
	mcopy -i $(IMAGE_NAME).hdd@@1M limine/limine-bios.sys ::/boot/limine
	mcopy -i $(IMAGE_NAME).hdd@@1M limine/BOOTX64.EFI ::/EFI/BOOT
	mcopy -i $(IMAGE_NAME).hdd@@1M limine/BOOTIA32.EFI ::/EFI/BOOT
endif
ifeq ($(KARCH),aarch64)
	mcopy -i $(IMAGE_NAME).hdd@@1M limine/BOOTAA64.EFI ::/EFI/BOOT
endif
ifeq ($(KARCH),riscv64)
	mcopy -i $(IMAGE_NAME).hdd@@1M limine/BOOTRISCV64.EFI ::/EFI/BOOT
endif
ifeq ($(KARCH),loongarch64)
	mcopy -i $(IMAGE_NAME).hdd@@1M limine/BOOTLOONGARCH64.EFI ::/EFI/BOOT
endif

.PHONY: clean
clean:
	$(MAKE) -C kernel clean
	rm -rf iso_root $(IMAGE_NAME).iso $(IMAGE_NAME).hdd

.PHONY: clean-disk
clean-disk:
	rm -f $(DISK_IMAGE)

.PHONY: clean-ext2
clean-ext2:
	rm -f $(EXT2_IMAGE)

.PHONY: distclean
distclean: clean clean-install
	$(MAKE) -C kernel distclean
	rm -rf limine ovmf

# ── Documentation ───────────────────────────────────────────────────────────
# `make docs` converts every docs/**/*.md (plus README.md / CONTRIBUTING.md) to
# HTML, builds rustdoc for the kernel and userspace crates, and serves the
# result at http://localhost:$(DOCS_PORT)/.
override DOCGEN := cargo run --quiet --manifest-path tools/docgen/Cargo.toml --release --

.PHONY: docs
docs: docs-build
	$(DOCGEN) serve $(DOCS_PORT)

.PHONY: docs-build
docs-build: docs-manual docs-code
	$(DOCGEN) index

.PHONY: docs-manual
docs-manual:
	$(DOCGEN) build

.PHONY: docs-code
docs-code: limine/limine
	$(MAKE) -C kernel doc
	$(MAKE) -C userspace doc
	rm -rf docs_html/code
	mkdir -p docs_html/code
	cp -r kernel/target/$(RUST_TARGET)/doc docs_html/code/kernel
	cp -r userspace/target/x86_64-unknown-none/doc docs_html/code/userspace

.PHONY: docs-serve
docs-serve:
	$(DOCGEN) serve $(DOCS_PORT)

.PHONY: clean-docs
clean-docs:
	rm -rf docs_html
