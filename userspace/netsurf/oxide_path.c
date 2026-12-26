/*
 * Path plotter for NetSurf's framebuffer frontend, which has none: fills and
 * strokes the lines and curves that SVG pictures are made of.
 *
 * Paths become a list of edges, filled by the non-zero winding rule with four
 * sample rows per pixel and exact horizontal coverage.
 */
#include <math.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include <libnsfb.h>
#include <libnsfb_plot.h>

#include "utils/errors.h"
#include "netsurf/plot_style.h"
#include "netsurf/plotters.h"
#include "framebuffer/oxide_path.h"

enum { ROWS = 4, MAX_EDGES = 1 << 17, MAX_WIDTH = 16384 };

struct point { float x, y; };
struct edges { struct { struct point a, b; } *e; int n, cap; bool failed; };
struct cross { float x; int dir; };

static void edge(struct edges *o, struct point a, struct point b)
{
    if (o->failed) return;
    if (o->n == o->cap) {
        int cap = o->cap ? o->cap * 2 : 256;
        void *p = cap <= MAX_EDGES ? realloc(o->e, cap * sizeof *o->e) : NULL;
        if (!p) { o->failed = true; return; }
        o->e = p;
        o->cap = cap;
    }
    o->e[o->n].a = a;
    o->e[o->n++].b = b;
}

static struct point mix(struct point a, struct point b, float t)
{
    return (struct point){ a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t };
}

static void curve(struct edges *o, struct point a, struct point b, struct point c, struct point d)
{
    float len = hypotf(b.x - a.x, b.y - a.y) + hypotf(c.x - b.x, c.y - b.y) + hypotf(d.x - c.x, d.y - c.y);
    int steps = len < 4 ? 2 : len > 4000 ? 64 : 2 + (int)sqrtf(len);
    struct point from = a;
    for (int i = 1; i <= steps; i++) {
        float t = (float)i / steps;
        struct point ab = mix(a, b, t), bc = mix(b, c, t), cd = mix(c, d, t);
        struct point to = i == steps ? d : mix(mix(ab, bc, t), mix(bc, cd, t), t);
        edge(o, from, to);
        from = to;
    }
}

/* The path as edges. `close`: also join the ends of open pieces, for filling.
 * False if the path is malformed. */
static bool trace(struct edges *o, const float *p, unsigned n, const float m[6], bool close)
{
    struct point start = { 0, 0 }, at = { 0, 0 }, q[3];
    for (unsigned i = 0; i < n;) {
        int op = (int)p[i++];
        unsigned points = op == PLOTTER_PATH_BEZIER ? 3 : op == PLOTTER_PATH_CLOSE ? 0 : 1;
        if (op < PLOTTER_PATH_MOVE || op > PLOTTER_PATH_BEZIER || n - i < points * 2) return false;
        for (unsigned k = 0; k < points; k++, i += 2) {
            q[k].x = m[0] * p[i] + m[2] * p[i + 1] + m[4];
            q[k].y = m[1] * p[i] + m[3] * p[i + 1] + m[5];
            if (!(fabsf(q[k].x) < 1e6f && fabsf(q[k].y) < 1e6f)) return false;
        }
        switch (op) {
        case PLOTTER_PATH_MOVE:
            if (close) edge(o, at, start);
            start = at = q[0];
            break;
        case PLOTTER_PATH_CLOSE: edge(o, at, start); at = start; break;
        case PLOTTER_PATH_LINE: edge(o, at, q[0]); at = q[0]; break;
        case PLOTTER_PATH_BEZIER: curve(o, at, q[0], q[1], q[2]); at = q[2]; break;
        }
    }
    if (close) edge(o, at, start);
    return true;
}

/* The outline of `path` drawn with a pen `w` wide. All pieces turn the same
 * way round, so that where they overlap they add up. */
static void stroke(struct edges *o, const struct edges *path, float w)
{
    float r = w / 2;
    for (int i = 0; i < path->n; i++) {
        struct point a = path->e[i].a, b = path->e[i].b;
        float len = hypotf(b.x - a.x, b.y - a.y);
        if (len < 1e-4f) continue;
        float nx = -(b.y - a.y) / len * r, ny = (b.x - a.x) / len * r;
        struct point c[4] = { { a.x - nx, a.y - ny }, { b.x - nx, b.y - ny },
                              { b.x + nx, b.y + ny }, { a.x + nx, a.y + ny } };
        for (int k = 0; k < 4; k++) edge(o, c[k], c[(k + 1) % 4]);
        /* Round off the joint with the next piece. */
        if (w > 1.5f && i + 1 < path->n && hypotf(path->e[i + 1].a.x - b.x, path->e[i + 1].a.y - b.y) < 0.01f) {
            struct point from = { b.x + r, b.y };
            for (int k = 1; k <= 12; k++) {
                float t = k * (float)(2 * M_PI / 12);
                struct point to = { b.x + r * cosf(t), b.y + r * sinf(t) };
                edge(o, from, to);
                from = to;
            }
        }
    }
}

static int by_x(const void *a, const void *b)
{
    float x = ((const struct cross *)a)->x, y = ((const struct cross *)b)->x;
    return (x > y) - (x < y);
}

static void fill(nsfb_t *nsfb, const struct edges *o, colour c)
{
    nsfb_bbox_t clip;
    uint8_t *buf;
    int stride, width, height;
    enum nsfb_format_e format;
    if (o->failed || !o->n || !nsfb_plot_get_clip(nsfb, &clip)) return;
    if (nsfb_get_buffer(nsfb, &buf, &stride) != 0 || !buf) return;
    nsfb_get_geometry(nsfb, &width, &height, &format);
    int red = 16, blue = 0;
    if (format == NSFB_FMT_XBGR8888 || format == NSFB_FMT_ABGR8888) { red = 0; blue = 16; }
    else if (format != NSFB_FMT_XRGB8888 && format != NSFB_FMT_ARGB8888) return;

    float x0 = 1e9f, y0 = 1e9f, x1 = -1e9f, y1 = -1e9f;
    for (int i = 0; i < o->n; i++) {
        struct point a = o->e[i].a, b = o->e[i].b;
        x0 = fminf(x0, fminf(a.x, b.x)); x1 = fmaxf(x1, fmaxf(a.x, b.x));
        y0 = fminf(y0, fminf(a.y, b.y)); y1 = fmaxf(y1, fmaxf(a.y, b.y));
    }
    if (clip.x0 < 0) clip.x0 = 0;
    if (clip.y0 < 0) clip.y0 = 0;
    if (clip.x1 > width) clip.x1 = width;
    if (clip.y1 > height) clip.y1 = height;
    if (clip.x0 < floorf(x0)) clip.x0 = floorf(x0);
    if (clip.y0 < floorf(y0)) clip.y0 = floorf(y0);
    if (clip.x1 > ceilf(x1)) clip.x1 = ceilf(x1);
    if (clip.y1 > ceilf(y1)) clip.y1 = ceilf(y1);
    int w = clip.x1 - clip.x0;
    if (w <= 0 || w > MAX_WIDTH || clip.y0 >= clip.y1) return;

    float *cover = malloc(w * sizeof *cover);
    struct cross *hits = malloc(o->n * sizeof *hits);
    for (int y = clip.y0; cover && hits && y < clip.y1; y++) {
        memset(cover, 0, w * sizeof *cover);
        for (int row = 0; row < ROWS; row++) {
            float sy = y + (row + 0.5f) / ROWS;
            int n = 0, wind = 0;
            for (int i = 0; i < o->n; i++) {
                struct point a = o->e[i].a, b = o->e[i].b;
                if ((a.y <= sy) == (b.y <= sy)) continue;
                hits[n].x = a.x + (sy - a.y) * (b.x - a.x) / (b.y - a.y);
                hits[n++].dir = a.y < b.y ? 1 : -1;
            }
            qsort(hits, n, sizeof *hits, by_x);
            for (int i = 0; i + 1 < n; i++) {
                wind += hits[i].dir;
                if (!wind) continue;
                float l = fmaxf(hits[i].x - clip.x0, 0), r = fminf(hits[i + 1].x - clip.x0, w);
                if (l >= r) continue;
                int li = l, ri = r;
                if (li == ri) { cover[li] += r - l; continue; }
                cover[li] += li + 1 - l;
                for (int x = li + 1; x < ri; x++) cover[x] += 1;
                if (ri < w) cover[ri] += r - ri;
            }
        }
        uint32_t *px = (uint32_t *)(buf + (size_t)y * stride) + clip.x0;
        for (int x = 0; x < w; x++) {
            uint32_t a = cover[x] * (256.0f / ROWS) + 0.5f;
            if (!a) continue;
            if (a > 256) a = 256;
            uint32_t d = px[x], out = 0xFF000000;
            for (int k = 0; k < 3; k++) {
                int shift = k == 0 ? red : k == 1 ? 8 : blue;
                uint32_t s = c >> (8 * k) & 0xFF;
                out |= ((d >> shift & 0xFF) * (256 - a) + s * a) >> 8 << shift;
            }
            px[x] = out;
        }
    }
    free(cover);
    free(hits);
}

nserror oxide_plot_path(nsfb_t *nsfb, const plot_style_t *style, const float *p, unsigned n, const float m[6])
{
    struct edges path = { 0 }, pen = { 0 };
    if (style->fill_colour != NS_TRANSPARENT && trace(&path, p, n, m, true))
        fill(nsfb, &path, style->fill_colour);
    if (style->stroke_colour != NS_TRANSPARENT && style->stroke_width > 0) {
        path.n = 0;
        float w = plot_style_fixed_to_float(style->stroke_width) * sqrtf(fabsf(m[0] * m[3] - m[1] * m[2]));
        if (trace(&path, p, n, m, false) && !path.failed) {
            stroke(&pen, &path, fmaxf(w, 0.75f));
            fill(nsfb, &pen, style->stroke_colour);
        }
    }
    free(path.e);
    free(pen.e);
    return NSERROR_OK;
}
