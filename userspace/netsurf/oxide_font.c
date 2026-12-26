/*
 * TrueType text for NetSurf on OxideOS.
 *
 * Installed as NetSurf's frontends/framebuffer/font_freetype.c. Reads the
 * glyph outlines of the fonts linked into the program and draws them with
 * anti-aliasing. There is no hinting, but the height of small text is adjusted
 * so that the tops of the lower-case letters fall on whole pixels.
 */
#include <math.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include "utils/nsoption.h"
#include "utils/utf8.h"
#include "netsurf/browser.h"
#include "netsurf/layout.h"
#include "netsurf/plot_style.h"
#include "netsurf/utf8.h"

#include "framebuffer/gui.h"
#include "framebuffer/font.h"

struct face {
    const uint8_t *p, *end;
    uint32_t cmap, glyf, loca, hmtx;
    int cmap_format, units, long_loca, nhm, nglyphs, xheight;
};

#define FONT(name) extern const uint8_t oxide_font_##name[], oxide_font_##name##_end[];
FONT(sans) FONT(sans_bold) FONT(serif) FONT(serif_bold) FONT(mono) FONT(mono_bold)
enum { SANS, SANS_BOLD, SERIF, SERIF_BOLD, MONO, MONO_BOLD, FACES };
static struct face faces[FACES];

static unsigned u16(const uint8_t *p) { return p[0] << 8 | p[1]; }
static int s16(const uint8_t *p) { return (int16_t)u16(p); }
static uint32_t u32(const uint8_t *p) { return (uint32_t)p[0] << 24 | p[1] << 16 | p[2] << 8 | p[3]; }

static uint32_t table(const struct face *f, const char *tag)
{
    int n = u16(f->p + 4);
    for (int i = 0; i < n; i++)
        if (!memcmp(f->p + 12 + i * 16, tag, 4)) return u32(f->p + 12 + i * 16 + 8);
    return 0;
}

static const uint8_t *outline(const struct face *f, int g, uint32_t *len)
{
    const uint8_t *l = f->p + f->loca;
    uint32_t a, b;
    if (g < 0 || g >= f->nglyphs) return NULL;
    if (f->long_loca) { a = u32(l + g * 4); b = u32(l + g * 4 + 4); }
    else { a = u16(l + g * 2) * 2; b = u16(l + g * 2 + 2) * 2; }
    *len = b - a;
    return b > a ? f->p + f->glyf + a : NULL;
}

static int glyph_index(const struct face *f, uint32_t c)
{
    const uint8_t *t = f->p + f->cmap;
    if (f->cmap_format == 12) {
        uint32_t lo = 0, hi = u32(t + 12);
        while (lo < hi) {
            uint32_t mid = (lo + hi) / 2;
            const uint8_t *g = t + 16 + mid * 12;
            if (c < u32(g)) hi = mid;
            else if (c > u32(g + 4)) lo = mid + 1;
            else return u32(g + 8) + c - u32(g);
        }
        return 0;
    }
    if (c > 0xFFFF) return 0;
    int segs = u16(t + 6) / 2;
    const uint8_t *ends = t + 14, *starts = ends + segs * 2 + 2, *deltas = starts + segs * 2, *offs = deltas + segs * 2;
    for (int i = 0; i < segs; i++) {
        if (c > u16(ends + i * 2)) continue;
        if (c < u16(starts + i * 2)) return 0;
        int off = u16(offs + i * 2);
        if (!off) return (c + u16(deltas + i * 2)) & 0xFFFF;
        int g = u16(offs + i * 2 + off + (c - u16(starts + i * 2)) * 2);
        return g ? (g + u16(deltas + i * 2)) & 0xFFFF : 0;
    }
    return 0;
}

static bool open_face(struct face *f, const uint8_t *p, const uint8_t *end)
{
    f->p = p;
    f->end = end;
    uint32_t head = table(f, "head"), hhea = table(f, "hhea"), maxp = table(f, "maxp"), cmap = table(f, "cmap");
    f->glyf = table(f, "glyf");
    f->loca = table(f, "loca");
    f->hmtx = table(f, "hmtx");
    if (!head || !hhea || !maxp || !cmap || !f->glyf || !f->loca || !f->hmtx) return false;
    f->units = u16(p + head + 18);
    f->long_loca = u16(p + head + 50);
    f->nhm = u16(p + hhea + 34);
    f->nglyphs = u16(p + maxp + 4);
    int n = u16(p + cmap + 2);
    for (int i = 0; i < n; i++) {
        uint32_t t = cmap + u32(p + cmap + 4 + i * 8 + 4);
        int fmt = u16(p + t);
        if ((fmt == 4 && !f->cmap_format) || fmt == 12) { f->cmap = t; f->cmap_format = fmt; }
    }
    if (!f->cmap || !f->units) return false;
    uint32_t len;
    const uint8_t *x = outline(f, glyph_index(f, 'x'), &len);
    f->xheight = x ? s16(x + 8) : f->units / 2;
    return true;
}

/* ── Drawing ─────────────────────────────────────────────────────────────── */

struct matrix { float a, b, c, d, e, f; };      /* x' = ax + cy + e, y' = bx + dy + f */
struct segs { float (*s)[4]; int n, cap; };

static void line(struct segs *o, float x0, float y0, float x1, float y1)
{
    if (o->n == o->cap) {
        int cap = o->cap ? o->cap * 2 : 256;
        void *q = realloc(o->s, cap * sizeof *o->s);
        if (!q) return;
        o->s = q;
        o->cap = cap;
    }
    float *s = o->s[o->n++];
    s[0] = x0; s[1] = y0; s[2] = x1; s[3] = y1;
}

static void curve(struct segs *o, float x0, float y0, float cx, float cy, float x1, float y1)
{
    float dd = fabsf(x0 - 2 * cx + x1) + fabsf(y0 - 2 * cy + y1);
    int n = 1 + (int)sqrtf(dd * 3);
    if (n > 24) n = 24;
    float px = x0, py = y0;
    for (int i = 1; i <= n; i++) {
        float t = (float)i / n, u = 1 - t;
        float x = u * u * x0 + 2 * u * t * cx + t * t * x1, y = u * u * y0 + 2 * u * t * cy + t * t * y1;
        line(o, px, py, x, y);
        px = x;
        py = y;
    }
}

static void walk(const struct face *f, int g, struct matrix m, struct segs *o, int depth)
{
    uint32_t len;
    const uint8_t *p = outline(f, g, &len);
    if (!p || depth > 5) return;
    int contours = s16(p);
    p += 10;
    if (contours < 0) {
        unsigned flags;
        do {
            flags = u16(p);
            int sub = u16(p + 2);
            p += 4;
            float e, h, a = 1, b = 0, c = 0, d = 1;
            if (flags & 1) { e = s16(p); h = s16(p + 2); p += 4; }
            else { e = (int8_t)p[0]; h = (int8_t)p[1]; p += 2; }
            if (!(flags & 2)) e = h = 0;        /* point matching: not used by these fonts */
            if (flags & 8) { a = d = s16(p) / 16384.f; p += 2; }
            else if (flags & 0x40) { a = s16(p) / 16384.f; d = s16(p + 2) / 16384.f; p += 4; }
            else if (flags & 0x80) {
                a = s16(p) / 16384.f; b = s16(p + 2) / 16384.f;
                c = s16(p + 4) / 16384.f; d = s16(p + 6) / 16384.f;
                p += 8;
            }
            struct matrix n = {
                m.a * a + m.c * b, m.b * a + m.d * b, m.a * c + m.c * d, m.b * c + m.d * d,
                m.a * e + m.c * h + m.e, m.b * e + m.d * h + m.f,
            };
            walk(f, sub, n, o, depth + 1);
        } while (flags & 0x20);
        return;
    }
    const uint8_t *ends = p;
    int points = contours ? u16(p + contours * 2 - 2) + 1 : 0;
    p += contours * 2;
    p += 2 + u16(p);
    struct pt { float x, y; uint8_t on; } *pts = malloc((points + 1) * sizeof *pts);
    uint8_t *fl = malloc(points + 1);
    if (!pts || !fl) { free(pts); free(fl); return; }
    for (int i = 0; i < points;) {
        uint8_t v = *p++;
        int rep = v & 8 ? *p++ : 0;
        for (; rep >= 0 && i < points; rep--) fl[i++] = v;
    }
    int v = 0;
    for (int i = 0; i < points; i++) {
        if (fl[i] & 2) { int d = *p++; v += fl[i] & 16 ? d : -d; }
        else if (!(fl[i] & 16)) { v += s16(p); p += 2; }
        pts[i].x = v;
        pts[i].on = fl[i] & 1;
    }
    v = 0;
    for (int i = 0; i < points; i++) {
        if (fl[i] & 4) { int d = *p++; v += fl[i] & 32 ? d : -d; }
        else if (!(fl[i] & 32)) { v += s16(p); p += 2; }
        float x = pts[i].x, y = v;
        pts[i].x = m.a * x + m.c * y + m.e;
        pts[i].y = m.b * x + m.d * y + m.f;
    }
    for (int c = 0, first = 0; c < contours; c++) {
        int last = u16(ends + c * 2), n = last - first + 1;
        if (n >= 2 && last < points) {
            struct pt *q = pts + first, start, cur, ctl = {0};
            bool have = false;
            int i = 0;
            if (q[0].on) { start = q[0]; i = 1; }
            else if (q[n - 1].on) { start = q[n - 1]; n--; }
            else { start.x = (q[0].x + q[n - 1].x) / 2; start.y = (q[0].y + q[n - 1].y) / 2; start.on = 1; }
            cur = start;
            for (; i <= n; i++) {
                struct pt t = i < n ? q[i] : start;
                if (t.on) {
                    if (have) curve(o, cur.x, cur.y, ctl.x, ctl.y, t.x, t.y);
                    else line(o, cur.x, cur.y, t.x, t.y);
                    cur = t;
                    have = false;
                } else {
                    if (have) {
                        float mx = (ctl.x + t.x) / 2, my = (ctl.y + t.y) / 2;
                        curve(o, cur.x, cur.y, ctl.x, ctl.y, mx, my);
                        cur.x = mx;
                        cur.y = my;
                    }
                    ctl = t;
                    have = true;
                }
            }
        }
        first = last + 1;
    }
    free(pts);
    free(fl);
}

/* Add the signed area an edge covers, row by row; a running sum over a row
 * then gives each pixel's coverage. */
static void edge(float *acc, int w, int h, const float *s)
{
    float x0 = s[0], y0 = s[1], x1 = s[2], y1 = s[3], dir = 1;
    if (y0 == y1) return;
    if (y0 > y1) { float t = x0; x0 = x1; x1 = t; t = y0; y0 = y1; y1 = t; dir = -1; }
    float dxdy = (x1 - x0) / (y1 - y0), x = x0;
    for (int y = (int)y0; y < h && y < y1; y++) {
        float top = y > y0 ? y : y0, bot = y + 1 < y1 ? y + 1 : y1, dy = bot - top;
        if (dy <= 0) continue;
        float xn = x + dxdy * dy, d = dy * dir, l = x < xn ? x : xn, r = x < xn ? xn : x;
        float *row = acc + y * (w + 2);
        int li = (int)l, ri = (int)ceilf(r);
        if (ri <= li + 1) {
            float mid = (l + r) / 2 - li;
            row[li] += d * (1 - mid);
            row[li + 1] += d * mid;
        } else {
            float inv = 1 / (r - l), a = 1 - (l - li), first = a * a * inv / 2;
            float tail = r - (ri - 1), last = tail * tail * inv / 2;
            row[li] += d * first;
            if (ri == li + 2) {
                row[li + 1] += d * (1 - first - last);
            } else {
                float second = inv * (a + .5f);
                row[li + 1] += d * (second - first);
                for (int i = li + 2; i < ri - 1; i++) row[i] += d * inv;
                float before = second + (ri - li - 3) * inv;
                row[ri - 1] += d * (1 - before - last);
            }
            row[ri] += d * last;
        }
        x = xn;
    }
}

static FT_Glyph render(int face, bool slant, float px, uint32_t c)
{
    const struct face *f = &faces[face];
    int g = glyph_index(f, c);
    if (!g && face != SANS) {
        int s = glyph_index(&faces[SANS], c);
        if (s) { f = &faces[SANS]; g = s; }
    }
    FT_Glyph out = calloc(1, sizeof *out);
    if (!out) return NULL;
    float scale = px / f->units, ys = scale;
    if (px < 32) {
        float xh = f->xheight * scale, want = floorf(xh + .5f);
        if (want >= 3) ys = scale * want / xh;
    }
    int hm = g < f->nhm ? g : f->nhm - 1;
    out->format = FT_GLYPH_FORMAT_BITMAP;
    out->advance.x = lroundf(u16(f->p + f->hmtx + hm * 4) * scale) * 65536L;
    out->bitmap.pixel_mode = FT_PIXEL_MODE_GRAY;

    struct segs o = {0};
    walk(f, g, (struct matrix){ scale, 0, slant ? scale * .2f : 0, -ys, 0, 0 }, &o, 0);
    if (!o.n) { free(o.s); return out; }
    float x0 = 1e9f, y0 = 1e9f, x1 = -1e9f, y1 = -1e9f;
    for (int i = 0; i < o.n; i++)
        for (int k = 0; k < 4; k += 2) {
            x0 = fminf(x0, o.s[i][k]); x1 = fmaxf(x1, o.s[i][k]);
            y0 = fminf(y0, o.s[i][k + 1]); y1 = fmaxf(y1, o.s[i][k + 1]);
        }
    int left = floorf(x0), top = floorf(y0), w = (int)ceilf(x1) - left + 1, h = (int)ceilf(y1) - top;
    if (w > 0 && h > 0 && w < 4096 && h < 4096) {
        float *acc = calloc((size_t)(w + 2) * h, sizeof *acc);
        unsigned char *b = malloc((size_t)w * h);
        if (acc && b) {
            for (int i = 0; i < o.n; i++) {
                float s[4] = { o.s[i][0] - left, o.s[i][1] - top, o.s[i][2] - left, o.s[i][3] - top };
                edge(acc, w, h, s);
            }
            for (int y = 0; y < h; y++) {
                float sum = 0;
                for (int x = 0; x < w; x++) {
                    sum += acc[y * (w + 2) + x];
                    float v = fabsf(sum);
                    b[y * w + x] = v >= 1 ? 255 : (int)(v * 255 + .5f);
                }
            }
            out->left = left;
            out->top = -top;
            out->bitmap.width = out->bitmap.pitch = w;
            out->bitmap.rows = h;
            out->bitmap.buffer = b;
            b = NULL;
        }
        free(acc);
        free(b);
    }
    free(o.s);
    return out;
}

/* ── Glyph cache ─────────────────────────────────────────────────────────── */

#define SLOTS 4096
static struct { uint64_t key; FT_Glyph g; } cache[SLOTS];

FT_Glyph fb_getglyph(const plot_font_style_t *s, uint32_t c)
{
    if (c == 0xA0) c = ' ';
    /* Controls and invisible joiners take no space. */
    if (c < 32 || (c >= 0x7F && c < 0xA0) || c == 0xAD || (c >= 0x200B && c <= 0x200F) ||
        (c >= 0x2028 && c <= 0x202E) || (c >= 0x2060 && c <= 0x206F) || c == 0xFEFF ||
        (c >= 0xFE00 && c <= 0xFE0F))
        return NULL;
    bool bold = s->weight >= 600, slant = s->flags & (FONTF_ITALIC | FONTF_OBLIQUE);
    int face = s->family == PLOT_FONT_FAMILY_SERIF ? SERIF : s->family == PLOT_FONT_FAMILY_MONOSPACE ? MONO : SANS;
    face += bold;
    /* Quarter pixels are precise enough. */
    int64_t px4 = (int64_t)s->size * browser_get_dpi() * 4 / (72 * PLOT_STYLE_SCALE);
    if (px4 < 24) px4 = 24;
    if (px4 > 2000) px4 = 2000;
    uint64_t key = (uint64_t)c << 24 | px4 << 8 | face << 1 | slant | 1ull << 63;
    unsigned slot = key * 0x9E3779B97F4A7C15ull >> 52;
    if (cache[slot].key != key) {
        FT_Glyph g = render(face, slant, px4 / 4.f, c);
        if (!g) return NULL;
        if (cache[slot].g) { free(cache[slot].g->bitmap.buffer); free(cache[slot].g); }
        cache[slot].g = g;
        cache[slot].key = key;
    }
    return cache[slot].g;
}

bool fb_font_init(void)
{
    return open_face(&faces[SANS], oxide_font_sans, oxide_font_sans_end) &&
           open_face(&faces[SANS_BOLD], oxide_font_sans_bold, oxide_font_sans_bold_end) &&
           open_face(&faces[SERIF], oxide_font_serif, oxide_font_serif_end) &&
           open_face(&faces[SERIF_BOLD], oxide_font_serif_bold, oxide_font_serif_bold_end) &&
           open_face(&faces[MONO], oxide_font_mono, oxide_font_mono_end) &&
           open_face(&faces[MONO_BOLD], oxide_font_mono_bold, oxide_font_mono_bold_end);
}

bool fb_font_finalise(void) { return true; }

/* ── Layout ──────────────────────────────────────────────────────────────── */

static int advance(const plot_font_style_t *s, const char *text, size_t len, size_t *at, uint32_t *c)
{
    *c = utf8_to_ucs4(text + *at, len - *at);
    *at = utf8_next(text, len, *at);
    FT_Glyph g = fb_getglyph(s, *c);
    return g ? g->advance.x >> 16 : 0;
}

nserror fb_font_width(const plot_font_style_t *s, const char *text, size_t len, int *width)
{
    uint32_t c;
    *width = 0;
    for (size_t at = 0; at < len;) *width += advance(s, text, len, &at, &c);
    return NSERROR_OK;
}

nserror fb_font_position(const plot_font_style_t *s, const char *text, size_t len, int x,
                         size_t *offset, int *actual)
{
    uint32_t c;
    int pos = 0;
    size_t at = 0;
    while (at < len) {
        size_t next = at;
        int w = advance(s, text, len, &next, &c);
        if (pos + w / 2 >= x) break;
        pos += w;
        at = next;
    }
    *offset = at;
    *actual = pos;
    return NSERROR_OK;
}

/* Where to break a line: the last space that fits, or the first there is. */
static nserror fb_font_split(const plot_font_style_t *s, const char *text, size_t len, int x,
                             size_t *offset, int *actual)
{
    uint32_t c;
    int pos = 0, space_x = 0;
    size_t space = 0;
    for (size_t at = 0; at < len;) {
        size_t here = at;
        int w = advance(s, text, len, &at, &c);
        if (c == ' ') { space = here; space_x = pos; }
        pos += w;
        if (pos > x && space) { *offset = space; *actual = space_x; return NSERROR_OK; }
    }
    *offset = len;
    *actual = pos;
    return NSERROR_OK;
}

static struct gui_layout_table layout_table = {
    .width = fb_font_width,
    .position = fb_font_position,
    .split = fb_font_split,
};
struct gui_layout_table *framebuffer_layout_table = &layout_table;
struct gui_utf8_table *framebuffer_utf8_table = NULL;
