/*
 * Installed as NetSurf's frontends/framebuffer/font_freetype.h: the few
 * FreeType names the framebuffer frontend uses, provided by oxide_font.c.
 */
#ifndef NETSURF_FB_FONT_FREETYPE_H
#define NETSURF_FB_FONT_FREETYPE_H

#include <stdint.h>
#include "netsurf/plot_style.h"

#define FT_GLYPH_FORMAT_BITMAP 1
#define FT_PIXEL_MODE_MONO 1
#define FT_PIXEL_MODE_GRAY 2

typedef struct glyph {
    int format;
    struct { long x, y; } advance;      /* 16.16 */
    int left, top;
    struct { int width, rows, pitch, pixel_mode; unsigned char *buffer; } bitmap;
} *FT_Glyph, *FT_BitmapGlyph;

FT_Glyph fb_getglyph(const plot_font_style_t *fstyle, uint32_t ucs4);

#endif
