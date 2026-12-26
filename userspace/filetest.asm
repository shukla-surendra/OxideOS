; filetest.asm — Create a file, write to it, read it back, then print contents
;
; Syscalls used:
;    2 (Open):  rdi = NUL-terminated path, rsi = flags, rdx = mode  → fd in rax
;    1 (Write): rdi = fd, rsi = buf ptr, rdx = count
;    0 (Read):  rdi = fd, rsi = buf ptr, rdx = count
;    3 (Close): rdi = fd
;  400 (Print): rdi = buf ptr, rsi = len
;   60 (Exit):  rdi = exit code
;
; Open flags are the Linux ones: 0 = read, 1 = write, 0x40 = create, 0x200 = truncate

bits 64
org 0x400000

    ; ── Print banner ─────────────────────────────────────────────────────────
    mov  rax, 400
    lea  rdi, [rel msg_banner]
    mov  rsi, msg_banner.end - msg_banner
    int  0x80

    ; ── Open file for writing (O_WRONLY | O_CREAT | O_TRUNC) ────────────────────
    mov  rax, 2
    lea  rdi, [rel filename]
    mov  rsi, 0x241        ; flags (Linux ABI: rsi=flags)
    xor  rdx, rdx          ; mode = 0
    int  0x80

    test rax, rax
    js   .open_fail

    mov  r15, rax           ; r15 = write fd

    ; ── Write message to file ────────────────────────────────────────────────
    mov  rax, 1
    mov  rdi, r15
    lea  rsi, [rel file_data]
    mov  rdx, file_data.end - file_data
    int  0x80

    ; ── Close write fd ───────────────────────────────────────────────────────
    mov  rax, 3
    mov  rdi, r15
    int  0x80

    ; ── Open file for reading (O_RDONLY = 0) ──────────────────────────────
    mov  rax, 2
    lea  rdi, [rel filename]
    mov  rsi, 0            ; flags = O_RDONLY (Linux ABI: rsi=flags)
    xor  rdx, rdx          ; mode = 0
    int  0x80

    test rax, rax
    js   .open_fail

    mov  r15, rax           ; r15 = read fd

    ; ── Read file contents into rbuf ─────────────────────────────────────────
    mov  rax, 0
    mov  rdi, r15
    lea  rsi, [rel rbuf]
    mov  rdx, 64
    int  0x80

    test rax, rax
    jle  .read_fail

    mov  r14, rax           ; bytes read

    ; ── Close read fd ────────────────────────────────────────────────────────
    mov  rax, 3
    mov  rdi, r15
    int  0x80

    ; ── Print "Read back: " label ────────────────────────────────────────────
    mov  rax, 400
    lea  rdi, [rel msg_readback]
    mov  rsi, msg_readback.end - msg_readback
    int  0x80

    ; ── Print the bytes we read ──────────────────────────────────────────────
    mov  rax, 400
    lea  rdi, [rel rbuf]
    mov  rsi, r14
    int  0x80

    ; ensure newline after content
    mov  rax, 400
    lea  rdi, [rel newline]
    mov  rsi, 1
    int  0x80

    ; ── Print success ────────────────────────────────────────────────────────
    mov  rax, 400
    lea  rdi, [rel msg_ok]
    mov  rsi, msg_ok.end - msg_ok
    int  0x80

    xor  rdi, rdi
    mov  rax, 60
    int  0x80

.open_fail:
    mov  rax, 400
    lea  rdi, [rel msg_open_fail]
    mov  rsi, msg_open_fail.end - msg_open_fail
    int  0x80
    mov  rdi, 1
    mov  rax, 60
    int  0x80

.read_fail:
    mov  rax, 400
    lea  rdi, [rel msg_read_fail]
    mov  rsi, msg_read_fail.end - msg_read_fail
    int  0x80
    mov  rdi, 1
    mov  rax, 60
    int  0x80

; ── Data ─────────────────────────────────────────────────────────────────────
msg_banner:
    db  "File I/O test", 10
.end:

filename:
    db  "/test.txt", 0
.end:

file_data:
    db  "Hello from OxideOS filesystem!"
.end:

msg_readback:
    db  "Read back: "
.end:

msg_ok:
    db  "File test passed!", 10
.end:

msg_open_fail:
    db  "Error: open failed", 10
.end:

msg_read_fail:
    db  "Error: read failed", 10
.end:

newline:    db  10

rbuf:
    times 64 db 0
