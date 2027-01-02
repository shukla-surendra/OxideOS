# Wayland

Graphical Linux programs draw their windows through Wayland. On OxideOS (x86-64)
the server is the program `wayland` (`userspace/wayland`). The desktop starts
it at boot, and again if it should die. Unmodified programs from Alpine's
packages work; try

```
pkg update
pkg install wayland-utils wev
wev
```

in `sh`. `wev` opens a window and prints the events it gets.

## How a window gets to the screen

1. A program connects to `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY` (`/tmp/wayland-0`)
   and shares memory with the server: a `memfd` or a file in `/dev/shm`.
2. When it says that a picture is finished, the server copies what changed and
   gives the memory back at once.
3. Each top-level window is a window of the desktop, which draws the title bar,
   moves, resizes, snaps and closes it as any other. The program is asked not to
   draw a frame of its own.
4. Subsurfaces and menus are painted into their window. If there are none, the
   program's picture goes to the desktop as it is.
5. At most every 16 ms, and only if they asked, programs hear that they may draw
   again.

If the size of a window and what the program draws differ, the program is asked
to follow the window. If it can't, the window follows the program. While
the user drags the edge or the window is maximized, the desktop's size stands.

## What the desktop does for it

The kernel knows nothing about Wayland. The server uses the window calls of all
programs and one more, `GuiControl` (441, see `kernel/gui/gui_proc.rs`): title,
size, state, screen size, and `EVENTS`, which makes a window *raw*:

- each event counts up an eventfd, so the server waits for windows and
  sockets with one `poll`;
- keys come as Linux's key numbers, pressed and released, with the modifiers;
- the mouse comes from the window under the pointer, also without focus, with all
  buttons; while one is held, it stays with the window it was pressed in;
- size changes are told, and closing is a question: the program may ask the
  user whether to save. If it doesn't answer for 3 seconds, closing the
  window again disconnects it.

Programs get a US keyboard map in the usual text form (`keymap.rs`). The clipboard is
the desktop's, for plain text.

## Interfaces

| Interface | Version | |
|---|---|---|
| `wl_compositor`, `wl_subcompositor` | 5, 1 | |
| `wl_shm` | 1 | ARGB8888, XRGB8888 |
| `wl_seat` | 7 | pointer and keyboard |
| `wl_output` | 4 | one screen, scale 1 |
| `xdg_wm_base` | 5 | windows and menus |
| `wl_data_device_manager` | 3 | copy and paste of text |
| `zxdg_decoration_manager_v1`, `org_kde_kwin_server_decoration_manager` | 1 | always the desktop's frame |
| `wp_viewporter` | 1 | |

## Safety

A program that breaks the rules gets `wl_display.error` and is disconnected,
the others go on. There are limits for objects, unsent messages, sizes and
connections. The server reads shared files with `pread`, so a program that
shortens one can't crash it.

All programs of the desktop belong to one user, and any of them can connect.
They don't see each other's windows or keys, but they do share the clipboard.

## Not supported

- **Drawing with the graphics card** (`linux-dmabuf`, OpenGL): there is no driver.
  Programs must draw with the processor, as most can.
- **Menus larger than their window** are cut off or moved; they can't reach
  outside of it.
- **Pointer shapes**: the arrow stays.
- Dragging things between windows, the middle-button clipboard, touch,
  turned pictures, real full screen (it maximizes), moving or resizing from
  inside the window, other keyboard layouts.
- 12 windows at most, with those of all native programs.
- ARM: programs don't run there yet.

## Tests

- `tools/test-wayland.py ISO` boots the desktop in QEMU and uses
  `waylandtest` (`userspace/hello_musl/waylandtest.c`) with mouse and
  keyboard. It checks what the program is told and what the screen shows.
  `waylandtest film` measures what a film costs other programs
  ([scheduler.md](scheduler.md#several-cores)). `waylandtest copies` kills 200 programs while
  their pictures are copied; all their windows and memory must come back.
- `userspace/wayland/tests/host.rs`: messages, painting and placing of menus,
  on the build machine.
