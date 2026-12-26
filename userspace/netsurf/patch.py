"""Apply the OxideOS changes to an unpacked NetSurf 3.11 tree.

Usage: patch.py DIR. Stops if the source is not what it expects.
"""
import sys

root = sys.argv[1]
FB = "frontends/framebuffer/"


def change(name, *pairs):
    path = f"{root}/{name}"
    with open(path, encoding="utf-8") as f:
        text = f.read()
    for old, new in pairs:
        if text.count(old) != 1:
            sys.exit(f"patch.py: {name}: expected once, found {text.count(old)} times: {old!r}")
        text = text.replace(old, new)
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)


# http: and https: go to oxide_fetch.c instead of libcurl.
change("content/fetch.c",
       ('#include "content/fetchers/curl.h"\n', '#include "framebuffer/oxide_fetch.h"\n'),
       ("#ifdef WITH_CURL\n\tret = fetch_curl_register();\n\tif (ret != NSERROR_OK) {\n\t\treturn ret;\n\t}\n#endif\n",
        "\tret = oxide_fetch_register();\n\tif (ret != NSERROR_OK) {\n\t\treturn ret;\n\t}\n"))

# OxideOS cannot map files.
change("utils/config.h", ("#define HAVE_MMAP\n", ""))

change(FB + "Makefile",
       ("S_FRONTEND += font_$(NETSURF_FB_FONTLIB).c", "S_FRONTEND += font_$(NETSURF_FB_FONTLIB).c oxide_fetch.c oxide_main.c oxide_path.c"))

# Parsing an SVG again, for another size, adds its shapes to the ones already
# there: start from an empty drawing. It may also first be sized before its box
# has a height, which leaves it flat: size it again when it is drawn.
change("content/handlers/image/svg.c",
       ("\t\tsource_data = content__get_source_data(c, &source_size);\n\n\t\tsvgtiny_parse(",
        "\t\tstruct svgtiny_diagram *empty = svgtiny_create();\n"
        "\t\tif (empty == NULL)\n\t\t\treturn;\n"
        "\t\tsvgtiny_free(svg->diagram);\n\t\tsvg->diagram = empty;\n"
        "\t\tsource_data = content__get_source_data(c, &source_size);\n\n\t\tsvgtiny_parse("),
       ("\t\treturn true;\n\t}\n\n\tif ((data->repeat_x == false)",
        "\t\treturn true;\n\t}\n\n"
        "\tif ((c->width <= 1 && data->width > 1) || (c->height <= 1 && data->height > 1)) {\n"
        "\t\t((svg_content *) c)->current_width = -1;\n"
        "\t\tsvg_reformat(c, data->width, data->height);\n\t}\n"
        "\tif (c->width <= 0 || c->height <= 0)\n\t\treturn true;\n\n"
        "\tif ((data->repeat_x == false)"))

# libnsfb says "false" for whatever lies wholly outside the clip. That is no
# error; reported as one, it showed up as a broken picture somewhere else.
name = f"{root}/{FB}framebuffer.c"
with open(name, encoding="utf-8") as f:
    text = f.read()
if text.count("return NSERROR_INVALID;") != 6:
    sys.exit("patch.py: framebuffer.c: unexpected number of plot errors")
with open(name, "w", encoding="utf-8") as f:
    f.write(text.replace("return NSERROR_INVALID;", "return NSERROR_OK;"))

# SVG pictures.
change(FB + "framebuffer.c",
       ('#include "framebuffer/gui.h"\n', '#include "framebuffer/gui.h"\n#include "framebuffer/oxide_path.h"\n'),
       ("\tNSLOG(netsurf, INFO, \"path unimplemented\");\n\treturn NSERROR_OK;\n",
        "\treturn oxide_plot_path(nsfb, pstyle, p, n, transform);\n"))

change(FB + "gui.c",
       ('main(int argc, char** argv)\n', 'netsurf_main(int argc, char** argv)\n'),
       ('strdup("~/.netsurf/Cookies"));\n\tnsoption_setnull_charp(cookie_jar, strdup("~/.netsurf/Cookies"));',
        'strdup("/root/.netsurf/Cookies"));\n'
        '\tnsoption_setnull_charp(cookie_jar, strdup("/root/.netsurf/Cookies"));\n'
        '\tnsoption_set_bool(enable_javascript, true);\n'
        '\tnsoption_set_int(max_fetchers, 8);\n'
        '\tnsoption_set_int(max_fetchers_per_host, 4);\n'
        '\tnsoption_set_int(memory_cache_size, 32 * 1024 * 1024);\n'),
       ("\tnsfb_enumerate_surface_types(framebuffer_pick_default_fename, NULL);\n", '\tfename = "oxide";\n'),
       ("\tfbtk_enable_oskb(fbtk);\n", "\tif (nsoption_bool(fb_osk)) fbtk_enable_oskb(fbtk);\n"),
       ("\terror = nsurl_create(text, &url);\n\tif (error != NSERROR_OK) {\n\t\tfb_warn_user",
        "\tchar *address = oxide_address(text);\n\tif (address == NULL)\n\t\treturn 0;\n"
        "\t/* The keyboard goes to the page now. */\n"
        "\tfor (struct gui_window *gw = window_list; gw != NULL; gw = gw->next)\n"
        "\t\tif (gw->bw == bw)\n\t\t\tfbtk_set_focus(gw->browser);\n"
        "\terror = nsurl_create(address, &url);\n\tfree(address);\n"
        "\tif (error != NSERROR_OK) {\n\t\tfb_warn_user"),
       ('#include "framebuffer/gui.h"\n', '#include "framebuffer/gui.h"\n#include "framebuffer/oxide_fetch.h"\n'),
       ("fewidth = 800;", "fewidth = 1000;"),
       ("feheight = 600;", "feheight = 700;"))

# The window system delivers characters, already shifted.
change(FB + "fbtk/event.c",
       ("\tint ucs4 = -1;\n\n\tif (mods & FBTK_MOD_LSHIFT",
        "\tint ucs4 = -1;\n\n\tif (mods == FBTK_MOD_CLEAR && code >= 32 && code < 127) return code;\n\n"
        "\tif (mods & FBTK_MOD_LSHIFT"))

# The address bar: Delete, select all (first click, Ctrl+A), copy and paste.
change(FB + "fbtk/text.c",
       ('#include "widget.h"\n',
        '#include "widget.h"\n#include "framebuffer/clipboard.h"\n#include "netsurf/clipboard.h"\n\n'
        "/* The text widget whose whole text is selected. */\n"
        "static fbtk_widget_t *all_selected;\n\n"
        "static void text_clear(fbtk_widget_t *widget)\n{\n"
        "\twidget->u.text.idx = widget->u.text.len = widget->u.text.width = 0;\n"
        "\twidget->u.text.text[0] = '\\0';\n}\n\n"
        "static void text_paste(fbtk_widget_t *widget)\n{\n"
        "\tchar *buf = NULL, *text;\n\tsize_t len = 0, n = 0, i;\n\n"
        "\tframebuffer_clipboard_table->get(&buf, &len);\n"
        "\tfor (i = 0; i < len; i++)\n"
        "\t\tif ((unsigned char)buf[i] >= ' ') buf[n++] = buf[i];\n"
        "\ttext = n ? realloc(widget->u.text.text, widget->u.text.len + n + 1) : NULL;\n"
        "\tif (text != NULL) {\n"
        "\t\twidget->u.text.text = text;\n\t\ttext += widget->u.text.idx;\n"
        "\t\tmemmove(text + n, text, widget->u.text.len - widget->u.text.idx + 1);\n"
        "\t\tmemcpy(text, buf, n);\n"
        "\t\twidget->u.text.idx += n;\n\t\twidget->u.text.len += n;\n"
        "\t}\n\tfree(buf);\n}\n"),
       ("\t\t/* Call the fb text plotting, baseline is 3/4 down the font */\n\t\tctx.plot->text(&ctx,\n\t\t\t       &font_style,\n\t\t\t       x, y,\n",
        "\t\tif (caret && all_selected == widget) {\n"
        "\t\t\tnsfb_bbox_t sel = { x, bbox.y0 + padding, x + widget->u.text.width, bbox.y1 - padding };\n"
        "\t\t\tif (sel.x0 < bbox.x0) sel.x0 = bbox.x0;\n"
        "\t\t\tif (sel.x1 > bbox.x1) sel.x1 = bbox.x1;\n"
        "\t\t\tnsfb_plot_rectangle_fill(root->u.root.fb, &sel, 0xFFFFD0A0);\n\t\t}\n\n"
        "\t\t/* Call the fb text plotting, baseline is 3/4 down the font */\n\t\tctx.plot->text(&ctx,\n\t\t\t       &font_style,\n\t\t\t       x, y,\n"),
       ("\tif (widget->u.text.text != NULL) {\n\t\tfree(widget->u.text.text);\n\t}\n\n\treturn 0;",
        "\tif (all_selected == widget)\n\t\tall_selected = NULL;\n\n"
        "\tif (widget->u.text.text != NULL) {\n\t\tfree(widget->u.text.text);\n\t}\n\n\treturn 0;"),
       ("\tswitch (value) {\n\tcase NSFB_KEY_BACKSPACE:\n",
        "\tif (all_selected == widget && value < NSFB_KEY_NUMLOCK) {\n"
        "\t\tbool ctrl = modifier & (FBTK_MOD_LCTRL | FBTK_MOD_RCTRL);\n\n"
        "\t\tif (ctrl && value == NSFB_KEY_c) {\n"
        "\t\t\tframebuffer_clipboard_table->set(widget->u.text.text,\n"
        "\t\t\t\t\twidget->u.text.len, NULL, 0);\n\t\t\treturn 0;\n\t\t}\n"
        "\t\tall_selected = NULL;\n"
        "\t\tif ((value >= 32 && value < NSFB_KEY_UP && (!ctrl || value == NSFB_KEY_v)) ||\n"
        "\t\t\t\tvalue == NSFB_KEY_BACKSPACE) {\n"
        "\t\t\ttext_clear(widget);\n\t\t\tcaret_moved = true;\n"
        "\t\t\tif (value == NSFB_KEY_BACKSPACE || value == NSFB_KEY_DELETE) value = NSFB_KEY_UP;\n"
        "\t\t}\n\t}\n\n"
        "\tswitch (value) {\n\tcase NSFB_KEY_BACKSPACE:\n"),
       ("\t\t\t/* CTRL pressed, don't enter any text */\n",
        "\t\t\t/* CTRL pressed, don't enter any text */\n"
        "\t\t\tif (value == NSFB_KEY_a) {\n\t\t\t\tall_selected = widget;\n"
        "\t\t\t\twidget->u.text.idx = widget->u.text.len;\n\t\t\t\tcaret_moved = true;\n\t\t\t}\n"
        "\t\t\tif (value == NSFB_KEY_v) {\n\t\t\t\ttext_paste(widget);\n"
        "\t\t\t\tfb_font_width(&font_style, widget->u.text.text,\n"
        "\t\t\t\t\t\twidget->u.text.len, &widget->u.text.width);\n"
        "\t\t\t\tcaret_moved = true;\n\t\t\t}\n"),
       ("\tsize_t idx;\n\n\tfb_text_font_style(widget, &fh, &border, &font_style);\n\n\twidget->u.text.idx = widget->u.text.len;\n",
        "\tsize_t idx;\n\n"
        "\tif (cbi->event->type != NSFB_EVENT_KEY_DOWN)\n\t\treturn 0;\n"
        "\tall_selected = fbtk_get_caret(widget, &fh, &fh, &fh) ? NULL : widget;\n\n"
        "\tfb_text_font_style(widget, &fh, &border, &font_style);\n\n\twidget->u.text.idx = widget->u.text.len;\n"),
       ("\tcase NSFB_KEY_RETURN:\n",
        "\tcase NSFB_KEY_DELETE:\n"
        "\t\tif (widget->u.text.idx >= widget->u.text.len)\n\t\t\tbreak;\n"
        "\t\tmemmove(widget->u.text.text + widget->u.text.idx,\n"
        "\t\t\t\twidget->u.text.text + widget->u.text.idx + 1,\n"
        "\t\t\t\twidget->u.text.len - widget->u.text.idx);\n"
        "\t\twidget->u.text.len--;\n"
        "\t\tfb_font_width(&font_style, widget->u.text.text,\n"
        "\t\t\t\twidget->u.text.len, &widget->u.text.width);\n"
        "\t\tcaret_moved = true;\n\t\tbreak;\n\n"
        "\tcase NSFB_KEY_RETURN:\n"))

# Share the clipboard with the other programs.
change(FB + "clipboard.c",
       ('#include "framebuffer/clipboard.h"\n', '#include "framebuffer/clipboard.h"\n#include "framebuffer/oxide_sys.h"\n'),
       ("\t*length = 0;\n\n\tif (gui",
        "\t*length = 0;\n\n"
        "\tlong n = oxide_call(OXIDE_CLIPBOARD_GET, 0, 0, 0, 0, 0);\n"
        "\tif (n > 0 && (*buffer = malloc(n))) {\n"
        "\t\tlong got = oxide_call(OXIDE_CLIPBOARD_GET, (long)*buffer, n, 0, 0, 0);\n"
        "\t\tif (got > 0) {\n\t\t\t*length = got < n ? got : n;\n\t\t\treturn;\n\t\t}\n"
        "\t\tfree(*buffer);\n\t\t*buffer = NULL;\n\t}\n\n\tif (gui"),
       ("\tgui_clipboard.buffer[gui_clipboard.length] = '\\0';\n",
        "\tgui_clipboard.buffer[gui_clipboard.length] = '\\0';\n"
        "\toxide_call(OXIDE_CLIPBOARD_SET, (long)buffer, length, 0, 0, 0);\n"))
