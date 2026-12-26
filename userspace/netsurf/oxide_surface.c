/*
 * OxideOS window surface for libnsfb.
 *
 * libnsfb draws into ordinary memory; the
 * changed part is copied into an OxideOS window with one system call.
 */

#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#include "libnsfb.h"
#include "libnsfb_plot.h"
#include "libnsfb_event.h"

#include "nsfb.h"
#include "surface.h"
#include "plot.h"
#include "oxide_sys.h"

enum { EV_KEY, EV_MOVE, EV_BUTTON, EV_FOCUS, EV_CLOSE, EV_WHEEL };

static long win = -1;
static nsfb_event_t queue[64];
static unsigned q_head, q_tail;
static char esc[8];             /* an escape sequence being collected */
static unsigned esc_len;

static void push(enum nsfb_event_type_e type, int code)
{
    if (q_tail - q_head == 64) return;
    nsfb_event_t *e = &queue[q_tail++ % 64];
    memset(e, 0, sizeof *e);
    e->type = type;
    if (type == NSFB_EVENT_CONTROL) e->value.controlcode = code;
    else e->value.keycode = code;
}

static void push_move(int x, int y)
{
    push(NSFB_EVENT_MOVE_ABSOLUTE, 0);
    nsfb_event_t *e = &queue[(q_tail - 1) % 64];
    e->value.vector.x = x;
    e->value.vector.y = y;
    e->value.vector.z = 0;
}

static void press(int code)
{
    push(NSFB_EVENT_KEY_DOWN, code);
    push(NSFB_EVENT_KEY_UP, code);
}

/* One byte from the keyboard: ASCII, a control character, or part of a
 * terminal escape sequence for the navigation keys. */
static void key(unsigned char c)
{
    if (esc_len == 1 && c != '[') { esc_len = 0; press(NSFB_KEY_ESCAPE); }
    if (esc_len) {
        esc[esc_len++] = c;
        if (esc_len == 2) return;
        if (c >= '0' && c <= '9' && esc_len < sizeof esc) return;
        esc_len = 0;
        switch (c) {
        case 'A': press(NSFB_KEY_UP); break;
        case 'B': press(NSFB_KEY_DOWN); break;
        case 'C': press(NSFB_KEY_RIGHT); break;
        case 'D': press(NSFB_KEY_LEFT); break;
        case 'H': press(NSFB_KEY_HOME); break;
        case 'F': press(NSFB_KEY_END); break;
        case '~':
            if (esc[2] == '3') press(NSFB_KEY_DELETE);
            if (esc[2] == '5') press(NSFB_KEY_PAGEUP);
            if (esc[2] == '6') press(NSFB_KEY_PAGEDOWN);
            break;
        }
        return;
    }
    switch (c) {
    case 27: esc[0] = 27; esc_len = 1; break;
    case 8: press(NSFB_KEY_BACKSPACE); break;
    case 9: press(NSFB_KEY_TAB); break;
    case 10: case 13: press(NSFB_KEY_RETURN); break;
    default:
        if (c < 27) {
            push(NSFB_EVENT_KEY_DOWN, NSFB_KEY_LCTRL);
            press('a' + c - 1);
            push(NSFB_EVENT_KEY_UP, NSFB_KEY_LCTRL);
        } else if (c >= 32 && c < 127) {
            press(c);
        }
    }
}

static void pump(nsfb_t *nsfb)
{
    struct { uint32_t kind; uint8_t d[12]; } ev;
    uint32_t w = 0, h = 0;

    /* A click can add four events: leave the rest with the kernel. */
    while (q_tail - q_head < 56 && oxide_call(OXIDE_GUI_POLL_EVENT, win, (long)&ev, 0, 0, 0) == 0) {
        int x = ev.d[0] | ev.d[1] << 8, y = ev.d[2] | ev.d[3] << 8;
        switch (ev.kind) {
        case EV_KEY: key(ev.d[0]); break;
        case EV_MOVE: push_move(x, y); break;
        case EV_BUTTON:
            push_move(x, y);
            push(ev.d[5] ? NSFB_EVENT_KEY_DOWN : NSFB_EVENT_KEY_UP,
                 ev.d[4] == 0 ? NSFB_KEY_MOUSE_1 : ev.d[4] == 1 ? NSFB_KEY_MOUSE_3 : NSFB_KEY_MOUSE_2);
            break;
        case EV_WHEEL:
            press((int8_t)ev.d[0] < 0 ? NSFB_KEY_MOUSE_4 : NSFB_KEY_MOUSE_5);
            break;
        case EV_CLOSE: push(NSFB_EVENT_CONTROL, NSFB_CONTROL_QUIT); break;
        }
    }
    /* Nothing followed the escape character: it was the Escape key. */
    if (esc_len == 1) { esc_len = 0; press(NSFB_KEY_ESCAPE); }

    static uint32_t last_w, last_h;
    oxide_call(OXIDE_GUI_GET_SIZE, win, (long)&w, (long)&h, 0, 0);
    if (w && h && (w != last_w || h != last_h)) {
        last_w = w; last_h = h;
        if ((int)w != nsfb->width || (int)h != nsfb->height) {
            push(NSFB_EVENT_RESIZE, 0);
            nsfb_event_t *e = &queue[(q_tail - 1) % 64];
            e->value.resize.w = w;
            e->value.resize.h = h;
        }
    }
}

static int oxide_defaults(nsfb_t *nsfb)
{
    nsfb->width = 1000;
    nsfb->height = 700;
    nsfb->format = NSFB_FMT_XRGB8888;
    select_plotters(nsfb);
    return 0;
}

static int set_buffer(nsfb_t *nsfb)
{
    uint8_t *p = realloc(nsfb->ptr, (size_t)nsfb->width * nsfb->height * 4);
    if (p == NULL) return -1;
    nsfb->ptr = p;
    nsfb->linelen = nsfb->width * 4;
    return 0;
}

static int oxide_initialise(nsfb_t *nsfb)
{
    static const char title[] = "NetSurf";
    uint32_t w = 0, h = 0;
    win = oxide_call(OXIDE_GUI_CREATE, (long)title, sizeof title - 1,
                     (long)((uint64_t)nsfb->width | (uint64_t)nsfb->height << 32), 0, 0);
    if (win < 0) return -1;
    /* The desktop may have had less room than asked for. */
    oxide_call(OXIDE_GUI_GET_SIZE, win, (long)&w, (long)&h, 0, 0);
    if (w && h) { nsfb->width = w; nsfb->height = h; }
    return set_buffer(nsfb);
}

static int oxide_set_geometry(nsfb_t *nsfb, int width, int height, enum nsfb_format_e format)
{
    int old_w = nsfb->width, old_h = nsfb->height;
    (void)format; /* the window is always XRGB */
    if (width > 0) nsfb->width = width;
    if (height > 0) nsfb->height = height;
    if (win >= 0 && set_buffer(nsfb) != 0) {
        nsfb->width = old_w;
        nsfb->height = old_h;
        return -1;
    }
    return 0;
}

static int oxide_finalise(nsfb_t *nsfb)
{
    if (win >= 0) oxide_call(OXIDE_GUI_DESTROY, win, 0, 0, 0, 0);
    win = -1;
    free(nsfb->ptr);
    nsfb->ptr = NULL;
    return 0;
}

static uint64_t now_ms(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static bool oxide_input(nsfb_t *nsfb, nsfb_event_t *event, int timeout)
{
    uint64_t end = now_ms() + (timeout > 0 ? timeout : 0);
    for (;;) {
        if (q_head == q_tail) pump(nsfb);
        if (q_head != q_tail) {
            *event = queue[q_head++ % 64];
            return true;
        }
        if (timeout >= 0 && now_ms() >= end) break;
        struct timespec nap = { 0, 10000000 };
        nanosleep(&nap, NULL);
    }
    if (timeout == 0) return false;
    memset(event, 0, sizeof *event);
    event->type = NSFB_EVENT_CONTROL;
    event->value.controlcode = NSFB_CONTROL_TIMEOUT;
    return true;
}

static int oxide_update(nsfb_t *nsfb, nsfb_bbox_t *box)
{
    int x0 = box->x0 > 0 ? box->x0 : 0, y0 = box->y0 > 0 ? box->y0 : 0;
    int x1 = box->x1 < nsfb->width ? box->x1 : nsfb->width;
    int y1 = box->y1 < nsfb->height ? box->y1 : nsfb->height;
    if (x0 >= x1 || y0 >= y1) return 0;
    oxide_call(OXIDE_GUI_BLIT, win, (long)(nsfb->ptr + (size_t)y0 * nsfb->linelen + x0 * 4),
               nsfb->linelen / 4, (long)((uint64_t)x0 | (uint64_t)y0 << 32),
               (long)((uint64_t)(x1 - x0) | (uint64_t)(y1 - y0) << 32));
    oxide_call(OXIDE_GUI_PRESENT, win, 0, 0, 0, 0);
    return 0;
}

/* The desktop draws the mouse pointer. */
static int oxide_cursor(nsfb_t *nsfb, struct nsfb_cursor_s *cursor)
{
    (void)nsfb; (void)cursor;
    return true;
}

static const nsfb_surface_rtns_t oxide_rtns = {
    .defaults = oxide_defaults,
    .initialise = oxide_initialise,
    .finalise = oxide_finalise,
    .input = oxide_input,
    .update = oxide_update,
    .cursor = oxide_cursor,
    .geometry = oxide_set_geometry,
};

/* The number is only a label; the Linux framebuffer surface is not built. */
NSFB_SURFACE_DEF(oxide, NSFB_SURFACE_LINUX, &oxide_rtns)
