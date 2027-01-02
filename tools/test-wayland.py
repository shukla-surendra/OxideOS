#!/usr/bin/env python3
"""Test the Wayland server: boot the desktop ISO in QEMU, run `waylandtest` from
the terminal, use its window with the mouse and keyboard, and check what the
program reports (on the serial port) and what the screen shows.

  tools/test-wayland.py oxide_os-x86_64.iso [--log FILE] [--shots DIR]
"""
import argparse, os, re, socket, subprocess, sys, tempfile, time

BLUE, GREEN, RED = (0x20, 0x60, 0xA0), (0x20, 0xC0, 0x40), (0xC0, 0x30, 0x20)
# waylandtest's window opens here: the top left of its content.
DESKTOP, TERMINAL = (200, 600), (560, 700)  # clear of the test's window

a = argparse.ArgumentParser()
a.add_argument("iso")
a.add_argument("--log")
a.add_argument("--shots", help="keep the screenshots here")
a.add_argument("--qemu", default="qemu-system-x86_64")
args = a.parse_args()
tmp = tempfile.mkdtemp(prefix="wayland")
log = args.log or os.path.join(tmp, "serial.log")
open(log, "w").close()
monitor = os.path.join(tmp, "m")
guest = subprocess.Popen([args.qemu, "-M", "pc", "-cpu", "max", "-m", "1G", "-smp", os.environ.get("CORES", "4"), "-display", "none", "-no-reboot",
                          "-cdrom", args.iso, "-boot", "d", "-serial", "file:" + log,
                          "-monitor", f"unix:{monitor},server,nowait"])
failed = []
seen = 0


def check(name, ok, detail=""):
    print(("ok    " if ok else "FAIL  ") + name + (f"  ({detail})" if detail and not ok else ""), flush=True)
    if not ok: failed.append(name)


def new_output():
    with open(log, errors="replace") as f: return f.read()[seen:]


def mark():
    global seen
    seen += len(new_output())


def expect(name, pattern, timeout=3):
    """Wait for a line that came after the last mark()."""
    end = time.time() + timeout
    while time.time() < end:
        if m := re.search(pattern, new_output()): check(name, True); return m
        time.sleep(.05)
    check(name, False, "got: " + " | ".join(new_output().split("\n")[-6:]))


def command(line):
    link.sendall((line + "\n").encode())
    reply = b""
    while not reply.endswith(b"(qemu) "): reply += link.recv(65536)


def move(dx, dy):
    """By this many pixels. Large steps count double in the desktop."""
    def step(v):
        d = abs(v)
        d = min(100, d // 2) if d >= 24 else min(4, d)
        send = d if v >= 0 else -d
        return send, send * 2 if d >= 12 else send
    while dx or dy:
        (x, went_x), (y, went_y) = step(dx), step(dy)
        command(f"mouse_move {x} {y}")
        dx -= went_x; dy -= went_y
        time.sleep(.015)
    time.sleep(.15)


def point(x, y):
    for _ in range(12): command("mouse_move -120 -120"); time.sleep(.012)
    move(x, y)


def button(mask): command(f"mouse_button {mask}"); time.sleep(.12)
def click(x, y, mask=1): point(x, y); button(mask); button(0)


def key(*names):
    for n in names: command(f"sendkey {n} 25"); time.sleep(.06)


def words(text):
    key(*[{" ": "spc"}.get(c, c) for c in text], "ret")


def screen(name):
    path = os.path.join(args.shots or tmp, name + ".ppm")
    time.sleep(.25)
    command("screendump " + path)
    data = open(path, "rb").read()
    head = re.match(rb"P6\s(\d+)\s(\d+)\s255\s", data)
    w = int(head[1])
    if not args.shots: os.unlink(path)
    start = head.end()
    return lambda x, y: tuple(data[start + 3 * (y * w + x):start + 3 * (y * w + x) + 3])


def pixels(name, shot, wanted):
    got = {at: shot(*at) for at in wanted}
    wrong = {at: c for at, c in got.items() if c != wanted[at]}
    check(name, not wrong, str(wrong))


try:
    end = time.time() + 60
    while "Desktop ready" not in new_output() and time.time() < end: time.sleep(.2)
    time.sleep(2)
    check("the desktop starts", "Desktop ready" in new_output())
    link = socket.socket(socket.AF_UNIX); link.connect(monitor); link.settimeout(10)
    command("")

    click(*TERMINAL)
    words("run waylandtest")
    expect("keymap", "waylandtest: keymap ok")
    expect("window opens with the size it wants", r"configure 400x300 states 4\r?\n")
    expect("gets the keyboard", "keyboard enters window")
    expect("frame callbacks", "30 frames")
    shot = screen("window")
    # Where the desktop put it: the first blue pixel is its contents' corner
    LEFT, TOP = next(((x, y) for y in range(40, 1000) for x in range(300, 1600) if shot(x, y) == BLUE), (760, 380))
    pixels("picture", shot, {(LEFT, TOP): BLUE, (LEFT + 399, TOP + 280): BLUE, (LEFT + 380, TOP + 299): BLUE, (LEFT + 19, TOP + 19): BLUE,
                             (LEFT + 20, TOP + 20): GREEN, (LEFT + 69, TOP + 69): GREEN, (LEFT + 70, TOP + 70): BLUE})
    check("nothing outside the window", shot(LEFT + 401, TOP + 100) != BLUE and shot(LEFT + 100, TOP + 301) != BLUE)

    mark(); key("a")
    expect("key", r"key 30 down\s+waylandtest: key 30 up")
    mark(); key("shift-ctrl-b")
    expect("modifiers", r"modifiers 1 locked(.|\n)*modifiers 5 locked(.|\n)*key 48 down(.|\n)*modifiers 0 locked")
    mark(); key("up")
    expect("arrow key", "key 103 down")
    mark(); point(LEFT + 30, TOP + 40)
    expect("pointer on the subsurface", r"pointer enters square at 10,20")
    button(1); button(0)
    expect("click, in its coordinates", r"button 272 down at 10,20\s+waylandtest: button 272 up at 10,20")
    mark(); command("mouse_move 0 0 -1")
    expect("wheel", r"wheel 10\b")

    mark(); click(LEFT + 300, TOP + 100, 2)
    expect("menu slides or flips into the window", r"menu at (180|280),101 size 120x160")
    expect("menu gets the keyboard", r"keyboard leaves window\s+waylandtest: keyboard enters menu")
    shot = screen("menu")
    x = 180 if "menu at 180" in new_output() else 280
    pixels("menu is drawn", shot, {(LEFT + x, TOP + 101): RED, (LEFT + x + 119, TOP + 260): RED, (LEFT + x - 1, TOP + 101): BLUE})
    mark(); click(*DESKTOP)
    expect("menu closes when the user clicks elsewhere", "menu dismissed")
    expect("loses the keyboard", "keyboard leaves")
    mark(); key("a", "b")
    time.sleep(.5)
    check("no keys without focus", "key " not in new_output(), new_output())
    click(LEFT + 200, TOP - 20)
    expect("title bar click gives the keyboard back", "keyboard enters window")
    pixels("menu is gone", screen("after"), {(LEFT + x + 60, TOP + 150): BLUE})

    mark(); key("c")
    expect("copy", "waylandtest: copied")
    time.sleep(.5); key("v")
    expect("paste", "pasted 'from waylandtest'")

    mark(); key("ctrl-c")
    time.sleep(.5); key("a")
    expect("Ctrl+C is for the program, not the terminal behind it", "key 30 down")
    expect("a new copy ends the old one", "copy replaced")
    # A terminal shows what is typed, and this one sends all it shows to the serial port.
    check("nothing typed reaches the terminal", not re.search(r"(?m)^[acv\^]+", new_output()), new_output())

    mark(); key("m")
    size = expect("maximize", r"configure (\d+)x(\d+) states 1 4")
    time.sleep(.5)
    if size:
        w, h = int(size[1]), int(size[2])
        shot = screen("maximized")
        check("fills the screen", shot(5, 200) == BLUE == shot(w - 5, 200) and shot(w // 2, 1000) == BLUE, str((shot(5, 200), shot(w // 2, 1000))))
    # The middle button of the title bar, under the desktop's own bar
    mark(); click(1920 - 50, 32 + 17)
    expect("back to its size", r"configure 400x300 states 4")
    time.sleep(.5)
    mark(); point(LEFT + 398, TOP + 298); button(1); move(100, 60); time.sleep(.3)
    expect("told while the user resizes", r"configure \d+x\d+ states 3 4")
    button(0)
    size = expect("and when it is over", r"configure (4[89]\d|50\d)x(3[56]\d) states 4\r?\n")
    if size:
        w, h = int(size[1]), int(size[2])
        pixels("resized picture", screen("resized"), {(LEFT + w - 14, TOP + h - 14): BLUE})

    mark(); click(LEFT + w - 20, TOP - 17)
    expect("close button asks the program", "asked to close")
    time.sleep(.7)
    check("window is gone", screen("closed")(LEFT + 200, TOP + 150) != BLUE)

    click(*TERMINAL); mark()
    words("waylandtest bad")
    expect("bad requests", "bad requests done", 25)
    check("each is refused", "FAILED" not in new_output() and new_output().count("refused") >= 8, new_output())
    mark(); words("waylandtest")
    expect("the server still works", "30 frames")
    mark(); key("q")
    expect("program ends", "waylandtest: ends")
    time.sleep(.7)
    check("its window goes with it", screen("ended")(LEFT + 200, TOP + 150) != BLUE)
    with open(log, errors="replace") as f: whole = f.read()
    check("server ran all the time", whole.count("spawned 'wayland'") == 1 and "panic" not in whole.lower())

    server = re.search(r"spawned 'wayland' pid=(\d+)", whole)[1]
    mark(); words(f"kill {server}")
    expect("a server that dies is started again", "spawned 'wayland'", 8)
    mark(); words("waylandtest")
    expect("and works", "30 frames")

    key("q"); time.sleep(.7)
    mark(); words("waylandtest film")
    film = expect("a film plays", r"film \d+x\d+: (\d+) pictures a second(.|\n)*film ends", 30)
    if film: check("at a good speed", int(film[1]) >= 10, film[1] + " a second")
    mark(); words("waylandtest copies")
    done = expect("programs killed while their pictures are copied", r"copies: \d+ rounds, (\d+) drew, 0 wrong, (-?\d+) KB less free", 60)
    if done:
        check("each of them got to draw", int(done[1]) == 200, done[1])
        check("their memory and windows come back", int(done[2]) < 4096, done[2] + " KB less")
    with open(log, errors="replace") as f: check("no panic", "panic" not in f.read().lower())
finally:
    guest.kill()
print(f"{len(failed)} failed" if failed else "all passed", "- serial log:", log)
sys.exit(bool(failed))
