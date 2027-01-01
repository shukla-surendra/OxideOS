# VS Code (VSCodium)

[VSCodium](https://vscodium.com) is VS Code without Microsoft's name and data collection. It
runs on OxideOS's desktop. Microsoft's own package does not: it is made for another C library (glibc).

Alpine has it only in `edge`, its branch for development. That changes the versions of all
packages, so **use a fresh disk**, not one with programs on it that you need. The download is
410 MB, and it takes 1.3 GB on the disk; 4 GB of memory were enough.

Type this in `sh`:

```
mkdir -p /etc/apk /etc/electron
echo https://dl-cdn.alpinelinux.org/alpine/edge/main > /etc/apk/repositories
echo https://dl-cdn.alpinelinux.org/alpine/edge/community >> /etc/apk/repositories
echo https://dl-cdn.alpinelinux.org/alpine/edge/testing >> /etc/apk/repositories
echo 'ELECTRON_FLAGS="--no-sandbox --user-data-dir=$HOME/.vscodium --ozone-platform=wayland"' > /etc/electron/oxide.conf
pkg update
pkg install vscodium font-dejavu font-liberation font-cantarell adwaita-icon-theme
```

Then start it from its icon in the dock, or with `codium`.

**Works:** writing a Python file with colours, saving it, files that were not saved come back
after a restart, and the terminal inside (`Ctrl+Shift+backtick`).

**Does not:** its sandbox, as with [Chromium](chromium.md), so open only folders and
extensions you trust. Enter
did not confirm the "Save As" window; click Save.

**Not tried:** whether it notices changes that other programs make to open files (OxideOS
reports them now), extensions, debugging, git, x86-64, VMware. It was tried on ARM64 in QEMU.
