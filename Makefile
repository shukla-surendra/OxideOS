# OxideOS: `make` lists the commands for using it, README.md explains them.
# For development there are also test, docs and clean: docs/dev_workflow.md.

MAKEFLAGS += -rR
.SUFFIXES:
.DEFAULT_GOAL := help

.PHONY: help
help:
	@echo "Run in QEMU, on Linux or a Mac:"
	@echo "  make run       OxideOS for Intel/AMD (x86-64)"
	@echo "  make run-arm   OxideOS for ARM; at full speed on an Apple Silicon Mac"
	@echo ""
	@echo "Build a virtual machine:"
	@echo "  make vm        for VMware or VirtualBox on an Intel/AMD computer"
	@echo "  make vm-arm    for VMware Fusion on an Apple Silicon Mac"
	@echo ""
	@echo "For a server, without the desktop:"
	@echo "  make server      a disk image that can become an AMI for EC2: docs/ec2.md"
	@echo "  make run-server  try it in QEMU"
	@echo ""
	@echo "Options:"
	@echo "  GUI=0          with run, run-arm: no desktop, a shell in this terminal"
	@echo "  SSH_PORT=2222  with run, run-arm: this port here leads to port 22 there"
	@echo "  RESOLUTION=1920x1080   size of the screen"
	@echo "  AUDIO=none     with run, run-arm: no sound card"

# Convenience macro to reliably declare user overridable variables.
override USER_VARIABLE = $(if $(filter $(origin $(1)),default undefined),$(eval override $(1) := $(2)))

# The processor to build for: x86_64 or aarch64. The commands above set it.
$(call USER_VARIABLE,KARCH,x86_64)
# GUI=0 builds the kernel without the desktop; its shell runs on the serial console.
$(call USER_VARIABLE,GUI,1)
export GUI
# PROGRAM_TESTS=1, with KARCH=aarch64: a kernel that runs test programs at the start.
$(call USER_VARIABLE,PROGRAM_TESTS,0)
export PROGRAM_TESTS
$(call USER_VARIABLE,DOCS_PORT,8000)

override IMAGE_NAME := oxide_os-$(KARCH)$(if $(filter 0,$(GUI)),-headless)$(if $(filter 1,$(PROGRAM_TESTS)),-tests)
override UNAME_S := $(shell uname -s)
comma := ,

# ── Disks ──────────────────────────────────────────────────────────────────
# The disk OxideOS mounts at /, where your files are. Made once, never overwritten, and
# not touched by `make clean`. One for each processor: installed programs are for one.
override ROOT_IMAGE := $(if $(filter aarch64,$(KARCH)),oxide_ext2-arm.img,oxide_ext2.img)
# 2 GB; the file only takes what is in use.
override ROOT_SIZE_MB := 2048
# Optional, seen at /disk: `make oxide_disk.img` creates it (4 MB, FAT16).
override DISK_IMAGE := oxide_disk.img

# mke2fs: Homebrew's e2fsprogs is keg-only, so also look outside PATH.
MKE2FS = $(shell PATH="$$PATH:/usr/sbin:/sbin:/opt/homebrew/opt/e2fsprogs/sbin:/usr/local/opt/e2fsprogs/sbin" command -v mke2fs)
override need_mke2fs = @test -n "$(MKE2FS)" || { echo "mke2fs not found: install e2fsprogs (apt/brew install e2fsprogs)"; exit 1; }
# With a journal of 16 MB (fs/journal.rs), as in ext3.
override JOURNAL := -j -J size=16
# An empty root disk in the file $(1)
override make_root = dd if=/dev/zero of=$(1).tmp bs=1048576 count=0 seek=$(ROOT_SIZE_MB) 2>/dev/null && \
	$(MKE2FS) -q -F -t ext2 $(JOURNAL) -b 4096 -L OXIDEEXT2 $(1).tmp && mv $(1).tmp $(1)

oxide_ext2.img oxide_ext2-arm.img smoke-root.img:
	$(need_mke2fs)
	$(call make_root,$@)

# What `run` depends on: the root disk if it can be made, otherwise a warning.
# Without it OxideOS still boots, with / in RAM.
.PHONY: root-disk
root-disk:
	@test -f $(ROOT_IMAGE) || $(MAKE) $(ROOT_IMAGE) || \
		echo "WARNING: no root disk; files will be lost when OxideOS shuts down."

# -s 1: FAT16 needs at least 4085 clusters, so they must be small ones here.
$(DISK_IMAGE):
	dd if=/dev/zero bs=512 count=8192 of=$@
	mkfs.fat -F 16 -s 1 -n OXIDEDISK $@

# ── Run in QEMU ────────────────────────────────────────────────────────────
# Quit with Ctrl+A, then X, when there is no window (GUI=0).

# Only disks that exist are attached. Looked up when the recipe runs, because
# root-disk may just have made one.
override image_exists = $(shell test -f $(1) && echo y)
override drive = $(if $(call image_exists,$(1)),-drive if=none$(comma)file=$(1)$(comma)format=raw$(comma)id=$(2) -device $(3)$(comma)drive=$(2))
override NET_USER := -netdev user,id=net0$(if $(SSH_PORT),$(comma)hostfwd=tcp:127.0.0.1:$(SSH_PORT)-:22)

ifeq ($(KARCH),aarch64)
# An Apple Silicon Mac runs it on its own processor, anything else emulates one.
# Not `-cpu max`: Limine v9 does not start the kernel on it.
ifeq ($(UNAME_S)-$(shell uname -m),Darwin-arm64)
override MACHINE := -M virt,gic-version=3 -accel hvf -cpu host
else
override MACHINE := -M virt,gic-version=2 -cpu cortex-a72
endif
override MACHINE += -device ramfb -device virtio-keyboard-device -device virtio-mouse-device \
	-drive if=pflash,unit=0,format=raw,file=ovmf/ovmf-code-aarch64.fd,readonly=on \
	-drive if=pflash,unit=1,format=raw,file=ovmf/ovmf-vars-aarch64.fd
override FIRMWARE := ovmf/ovmf-code-aarch64.fd ovmf/ovmf-vars-aarch64.fd
override NETWORK := $(NET_USER) -device e1000e,netdev=net0
override DISKS = $(call drive,$(ROOT_IMAGE),root,virtio-blk-device) $(call drive,$(DISK_IMAGE),fat,virtio-blk-device)
else
# `pc` starts with the BIOS that QEMU brings and has the old IDE ports that the disk
# driver needs; q35 has neither. KVM where this user may use it: much faster.
ifeq ($(shell test "$$(uname -m)" = x86_64 && test -w /dev/kvm && echo y),y)
override MACHINE := -M pc -accel kvm -cpu host
else
override MACHINE := -M pc -cpu max
endif
# An absolute mouse. Not on a Mac: its first report is a click at the top left corner,
# where the menu is.
ifneq ($(UNAME_S),Darwin)
override MACHINE += -device qemu-xhci,id=xhci -device usb-tablet
endif
override NETWORK := $(NET_USER) -device rtl8139,netdev=net0
override DISKS = $(call drive,$(DISK_IMAGE),fat,ide-hd$(comma)bus=ide.0$(comma)unit=0) $(call drive,$(ROOT_IMAGE),root,ide-hd$(comma)bus=ide.1$(comma)unit=1)
endif

# What QEMU plays sound with: the first one that this QEMU has. AUDIO=none for no sound.
AUDIO = $(or $(firstword $(filter coreaudio pipewire pa alsa sdl,$(shell qemu-system-$(KARCH) -audiodev help 2>/dev/null))),none)
override SOUND = $(if $(filter-out none,$(AUDIO)),-audiodev $(AUDIO)$(comma)id=snd0 -device intel-hda -device hda-output$(comma)audiodev=snd0)

ifeq ($(GUI),0)
override SCREEN := -display none -serial mon:stdio
else
# Homebrew's QEMU has no SDL.
$(call USER_VARIABLE,DISPLAY_BACKEND,$(if $(filter Darwin,$(UNAME_S)),cocoa,sdl))
override SCREEN := -display $(DISPLAY_BACKEND) -serial stdio
endif

# Processor cores of the machine in QEMU.
$(call USER_VARIABLE,CORES,4)
# More options for QEMU, for example QEMUFLAGS="-m 4G"
$(call USER_VARIABLE,QEMUFLAGS,)

.PHONY: run run-arm
run: root-disk $(FIRMWARE) $(IMAGE_NAME).iso
	qemu-system-$(KARCH) $(MACHINE) -m 2G -smp $(CORES) $(SCREEN) \
		-cdrom $(IMAGE_NAME).iso -boot d $(DISKS) $(NETWORK) $(SOUND) $(QEMUFLAGS)

run-arm:
	$(MAKE) run KARCH=aarch64 RESOLUTION=$(or $(RESOLUTION),1920x1080)

# ── Virtual machines ───────────────────────────────────────────────────────
# Each is a folder. Running the command again puts the new build in it and keeps the
# machine's settings and its 2 GB disk with your files.
VM     := oxide_os-x86.vmwarevm
VM_ARM := oxide_os.vmwarevm

# A suspended machine would go on with the old build.
override not_suspended = @if ls $(1)/*.vmss >/dev/null 2>&1; then \
		echo "The machine in $(1) is suspended (closing its window does that)."; \
		echo "Open it, choose Activities > Shut Down, then run this again."; exit 1; fi

# One that runs keeps the old build until it is shut down.
override say_running = @if ls -d $(1)/*.vmx.lck >/dev/null 2>&1; then \
		echo "!  The machine is running, with the old build. Shut it down in OxideOS, then open it again:"; \
		echo "   restarting programs, or the window, is not enough."; fi

.PHONY: vm
vm:
	$(call not_suspended,$(VM))
	$(need_mke2fs)
	$(MAKE) KARCH=x86_64 GUI=1 oxide_os-x86_64.iso
	mkdir -p $(VM)
	cp oxide_os-x86_64.iso $(VM)/oxide_os.iso
	test -f $(VM)/oxide_os.vmx || cp tools/vmware-x86.vmx $(VM)/oxide_os.vmx
	grep -q '^sound\.' $(VM)/oxide_os.vmx || grep '^sound\.' tools/vmware-x86.vmx >> $(VM)/oxide_os.vmx
	@if [ ! -f $(VM)/files.vmdk ]; then \
		set -e; echo "Creating the machine's disk"; \
		$(call make_root,$(VM)/files.raw); \
		qemu-img convert -f raw -O vmdk -o subformat=monolithicSparse,adapter_type=ide $(VM)/files.raw $(VM)/files.vmdk; \
		rm $(VM)/files.raw; \
	fi
	@echo ""
	@echo "✓  Copy the folder $(VM) to an Intel/AMD computer."
	@echo "   VMware:      open oxide_os.vmx"
	@echo "   VirtualBox:  new machine with oxide_os.iso and the disk files.vmdk; see README.md"

# files-flat.vmdk is a plain disk image, which files.vmdk describes. The
# desktop draws everything twice as large on a screen this big, and Fusion shows its
# pixels one to one on a Retina display (gui.fitGuest... in the .vmx), so that it is sharp
# and the window has the size of 1280x800.
.PHONY: vm-arm
vm-arm:
	$(call not_suspended,$(VM_ARM))
	$(need_mke2fs)
	$(MAKE) KARCH=aarch64 GUI=1 oxide_os-aarch64.iso RESOLUTION=$(or $(RESOLUTION),2560x1600)
	mkdir -p $(VM_ARM)
	cp oxide_os-aarch64.iso $(VM_ARM)/oxide_os.iso
	test -f $(VM_ARM)/oxide_os.vmx || cp tools/vmware-arm.vmx $(VM_ARM)/oxide_os.vmx
	@# Machines made before there was a disk, a network card, sound, or a sharp screen
	grep -q '^sata0:0\.' $(VM_ARM)/oxide_os.vmx || grep '^sata0:0\.' tools/vmware-arm.vmx >> $(VM_ARM)/oxide_os.vmx
	grep -q '^ethernet0\.' $(VM_ARM)/oxide_os.vmx || grep '^ethernet0\.' tools/vmware-arm.vmx >> $(VM_ARM)/oxide_os.vmx
	grep -q '^sound\.' $(VM_ARM)/oxide_os.vmx || grep '^sound\.' tools/vmware-arm.vmx >> $(VM_ARM)/oxide_os.vmx
	@# Without this, the machine's clock is set to the Mac's local time instead of UTC
	grep -q '^rtc\.diffFromUTC' $(VM_ARM)/oxide_os.vmx || grep '^rtc\.diffFromUTC' tools/vmware-arm.vmx >> $(VM_ARM)/oxide_os.vmx
	grep -q '^gui\.fitGuest' $(VM_ARM)/oxide_os.vmx || grep '^gui\.fitGuest' tools/vmware-arm.vmx >> $(VM_ARM)/oxide_os.vmx
	@if [ ! -f $(VM_ARM)/files-flat.vmdk ]; then \
		set -e; echo "Creating the machine's disk"; \
		cp tools/vmware-files.vmdk $(VM_ARM)/files.vmdk; \
		$(call make_root,$(VM_ARM)/files-flat.vmdk); \
	fi
	@echo ""
	$(call say_running,$(VM_ARM))
	@echo "✓  Open it with:  open $(VM_ARM)"

# `make grow-vm-arm` makes the disk of the ARM machine larger and keeps the files on it:
# 8 GB, or DISK_GB=... The file takes only what is in use. The machine must be shut down.
DISK_GB ?= 8
.PHONY: grow-vm-arm
grow-vm-arm:
	$(call not_suspended,$(VM_ARM))
	@if ls -d $(VM_ARM)/*.vmx.lck >/dev/null 2>&1; then echo "The machine is running. Shut it down in OxideOS, then run this again."; exit 1; fi
	$(need_mke2fs)
	@set -e; disk=$(VM_ARM)/files-flat.vmdk; tools=$$(dirname "$(MKE2FS)"); \
	test -f $$disk || { echo "There is no $$disk; make vm-arm creates it."; exit 1; }; \
	old=$$(wc -c < $$disk); new=$$(($(DISK_GB) * 1024 * 1024 * 1024)); \
	if [ $$new -le $$old ]; then echo "The disk has $$((old / 1024 / 1024 / 1024)) GB already."; exit 0; fi; \
	$$tools/e2fsck -fp $$disk || [ $$? -le 1 ] || { echo "The disk has errors; it was not made larger."; exit 1; }; \
	$$tools/resize2fs $$disk $(DISK_GB)G; \
	sed -i.old -E "s/^RW [0-9]+ /RW $$((new / 512)) /; s/(cylinders = )\"[0-9]+\"/\1\"$$((new / 512 / 255 / 63))\"/" $(VM_ARM)/files.vmdk; \
	$$tools/e2fsck -fn $$disk >/dev/null && echo "✓  The disk has $(DISK_GB) GB now."

# ── Image for a USB drive ──────────────────────────────────────────────────
# `make oxide_install.img`, then install.sh writes it to a drive. x86-64 only.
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

$(INSTALL_IMAGE): limine/limine kernel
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
	$(MKE2FS) -q -F -t ext2 $(JOURNAL) -b 4096 -L OXIDEROOT \
		-E offset=$$(($(INSTALL_ROOT_START) * 512)) $(INSTALL_IMAGE) $$(($(INSTALL_ROOT_SECTORS) / 2))k
	@echo ""
	@echo "✓  $(INSTALL_IMAGE) ready ($(INSTALL_SIZE_MB) MB)"
	@echo "   Write it to a USB drive with:  sudo ./install.sh /dev/sdX"

# ── Server image, for EC2 ──────────────────────────────────────────────────
# `make server`: one disk with the system without the desktop, for a cloud or any other
# virtual machine with NVMe or IDE disks. docs/ec2.md says how it becomes an AMI.
# Partition 1 (type EF, 64 MB): Limine and the kernel, for BIOS and UEFI.
# Partition 2 (type 83, the rest): ext2, mounted at /, with the files of tools/server-root.
# The file takes only what is in use, but is as large as the disk is to be: OxideOS
# can't make a file system larger that it runs on.
SERVER_GB ?= 8
override SERVER_IMAGE := oxide_os-server.img
override SERVER_ROOT_START := 133120
override SERVER_ROOT_SECTORS = $(shell echo $$(($(SERVER_GB) * 2097152 - $(SERVER_ROOT_START))))

.PHONY: server
server:
	$(MAKE) KARCH=x86_64 GUI=0 $(SERVER_IMAGE)

$(SERVER_IMAGE): limine/limine kernel
	$(need_mke2fs)
	@test $(SERVER_GB) -ge 1 && test $(SERVER_GB) -le 128
	dd if=/dev/zero of=$@.tmp bs=1048576 count=0 seek=$$(($(SERVER_GB) * 1024)) 2>/dev/null
	python3 tools/write-mbr.py $@.tmp ef:2048:131072 83:$(SERVER_ROOT_START):$(SERVER_ROOT_SECTORS)
	./limine/limine bios-install $@.tmp
	mformat -i $@.tmp@@1M -T 131072 -h 255 -s 63 -c 1 -F -v OXIDEEFI ::
	mmd -i $@.tmp@@1M ::/EFI ::/EFI/BOOT ::/boot ::/boot/limine
	mcopy -i $@.tmp@@1M limine/BOOTX64.EFI ::/EFI/BOOT/
	mcopy -i $@.tmp@@1M limine/limine-bios.sys ::/boot/limine/
	mcopy -i $@.tmp@@1M tools/limine-server.conf ::/boot/limine/limine.conf
	mcopy -i $@.tmp@@1M kernel/kernel ::/boot/
	# With meta_bg the kernel can enlarge the filesystem on a larger volume (ext2::grow).
	$(MKE2FS) -q -F -t ext2 $(JOURNAL) -O meta_bg,^resize_inode -b 4096 -L OXIDEROOT -E offset=$$(($(SERVER_ROOT_START) * 512)),root_owner=0:0 \
		-d tools/server-root $@.tmp $$(($(SERVER_ROOT_SECTORS) / 2))k
	mv $@.tmp $@
	@echo "✓  $@ is ready. To try it: make run-server. To make an AMI of it: docs/ec2.md"

# As on EC2: an NVMe disk, and nothing else but the serial console. The network card is
# another one, because QEMU doesn't have EC2's.
.PHONY: run-server
run-server:
	test -f $(SERVER_IMAGE) || $(MAKE) server
	qemu-system-x86_64 $(MACHINE) -m 2G -smp $(CORES) -display none -serial mon:stdio \
		-drive if=none,file=$(SERVER_IMAGE),format=raw,id=root -device nvme,drive=root,serial=root,bootindex=1 \
		$(NETWORK) $(QEMUFLAGS)

# ── Tests ──────────────────────────────────────────────────────────────────
# They use disks of their own, never yours.
.PHONY: test test-x86 test-arm
test:
	$(MAKE) test-x86
	$(MAKE) test-arm

# Boots the kernel without the desktop and uses its serial shell. Then writes files, cuts
# the power, boots again and reads them; e2fsck checks what the kernel wrote.
test-x86:
	$(need_mke2fs)
	$(MAKE) KARCH=x86_64 GUI=0 oxide_os-x86_64-headless.iso
	python3 tools/smoke-headless.py oxide_os-x86_64-headless.iso --log smoke-headless.log
	rm -f smoke-root.img
	$(MAKE) smoke-root.img
	python3 tools/smoke-headless.py oxide_os-x86_64-headless.iso --log smoke-persist.log --root-disk smoke-root.img
	$(dir $(MKE2FS))e2fsck -p smoke-root.img || [ $$? -le 1 ]
	$(dir $(MKE2FS))e2fsck -fn smoke-root.img
	python3 tools/test-hardware.py oxide_os-x86_64-headless.iso --e2fsprogs "$(dir $(MKE2FS))" --log smoke-hardware.log
	python3 tools/test-journal.py oxide_os-x86_64-headless.iso
	python3 tools/test-accounts.py oxide_os-x86_64-headless.iso --log smoke-accounts.log
	python3 tools/test-calls.py oxide_os-x86_64-headless.iso
	python3 tools/test-install.py oxide_os-x86_64-headless.iso --log smoke-install.log
	rm -f smoke-root.img

# Runs test programs on several emulated processors and, on an Apple Silicon Mac, on the
# real one. The image does the same in VMware Fusion. GUI=0: the kernel without the desktop.
override ARM_TESTS := oxide_os-aarch64$(if $(filter 0,$(GUI)),-headless)-tests.iso
test-arm:
	$(need_mke2fs)
	$(MAKE) KARCH=aarch64 PROGRAM_TESTS=1 ovmf/ovmf-code-aarch64.fd ovmf/ovmf-vars-aarch64.fd $(ARM_TESTS)
	python3 tools/test-arm.py $(ARM_TESTS) --e2fsprogs $(dir $(MKE2FS))

# ── What the commands are made of ──────────────────────────────────────────
# UEFI firmware for ARM: a copy of what comes with QEMU (Homebrew) or with the package
# qemu-efi-aarch64 (Debian, Ubuntu). A copy, because the machine writes to the second file.
override QEMU_SHARE = $(dir $(shell command -v qemu-system-aarch64))../share
ovmf/ovmf-code-aarch64.fd: override FROM = $(QEMU_SHARE)/qemu/edk2-aarch64-code.fd /usr/share/AAVMF/AAVMF_CODE.fd
ovmf/ovmf-vars-aarch64.fd: override FROM = $(QEMU_SHARE)/qemu/edk2-aarch64-vars.fd $(QEMU_SHARE)/qemu/edk2-arm-vars.fd /usr/share/AAVMF/AAVMF_VARS.fd
ovmf/ovmf-code-aarch64.fd ovmf/ovmf-vars-aarch64.fd:
	@mkdir -p ovmf
	@for f in $(FROM); do if [ -f $$f ]; then cp $$f $@ && chmod u+w $@ && exit; fi; done; \
		echo "No UEFI firmware for ARM found: install qemu (Homebrew) or qemu-efi-aarch64 (Debian, Ubuntu)"; exit 1

limine/limine:
	rm -rf limine
	git clone https://github.com/limine-bootloader/limine.git --branch=v9.x-binary --depth=1
	$(MAKE) -C limine

.PHONY: userspace
userspace:
	$(MAKE) -C userspace KARCH=$(KARCH)

.PHONY: kernel
kernel: userspace
ifeq ($(PROGRAM_TESTS),1)
	$(MAKE) -C userspace arm-tests
endif
	$(MAKE) -C kernel KARCH=$(KARCH)

$(IMAGE_NAME).iso: limine/limine kernel
	rm -rf iso_root
	mkdir -p iso_root/boot
	cp -v kernel/kernel iso_root/boot/
	mkdir -p iso_root/boot/limine
	cp -v limine.conf iso_root/boot/limine/
ifneq ($(RESOLUTION),)
	sed -e 's/^\( *resolution:\).*/\1 $(RESOLUTION)/' -e 's/screen=.*/screen=$(RESOLUTION)/' limine.conf > iso_root/boot/limine/limine.conf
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
	rm -rf iso_root

# Not userspace/bin: programs there may have taken long to build (NetSurf).
.PHONY: clean
clean:
	$(MAKE) -C kernel clean
	cd userspace && cargo clean
	rm -rf iso_root docs_html oxide_os-*.iso $(INSTALL_IMAGE)

# ── Documentation ──────────────────────────────────────────────────────────
# Converts docs/**/*.md, README.md and CONTRIBUTING.md to HTML, builds rustdoc for the
# kernel and the programs, and serves both.
override DOCGEN := cargo run --quiet --manifest-path tools/docgen/Cargo.toml --release --

.PHONY: docs
docs: limine/limine
	$(DOCGEN) build
	$(MAKE) -C kernel doc
	$(MAKE) -C userspace doc
	rm -rf docs_html/code
	mkdir -p docs_html/code
	cp -r kernel/target/x86_64-unknown-none/doc docs_html/code/kernel
	cp -r userspace/target/x86_64-unknown-none/doc docs_html/code/userspace
	$(DOCGEN) index
	$(DOCGEN) serve $(DOCS_PORT)
