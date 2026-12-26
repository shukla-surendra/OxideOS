/*
 * A small XML parser behind expat's interface, for SVG images.
 *
 * Non-validating, UTF-8 only, never reads external entities. The document is
 * collected and parsed when complete. Every buffer is bounded by the size of
 * the input, except entity expansion, which has its own limits.
 */
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include "expat.h"

#define MAX_DEPTH 256
#define MAX_ATTRS 256
#define MAX_ENTITIES 128
#define MAX_ENTITY_LEN 4096

struct str { char *p; size_t len, cap; };
struct ns { char *prefix, *uri; int depth; };
struct entity { char *name, *value; };

struct XML_ParserStruct {
    struct str doc;
    void *user;
    XML_StartElementHandler start; XML_EndElementHandler end;
    XML_PlainHandler cdata_start, cdata_end;
    XML_CharacterDataHandler text;
    XML_CommentHandler comment;
    XML_StartDoctypeDeclHandler doctype;
    char sep;
    struct ns *ns; size_t nns, cns;
    struct entity ent[MAX_ENTITIES]; int nent;
    char *open[MAX_DEPTH]; int depth;
};

static bool add(struct str *s, const char *p, size_t n)
{
    if (s->len + n + 1 > s->cap) {
        size_t cap = (s->len + n + 1) * 2;
        char *q = realloc(s->p, cap);
        if (!q) return false;
        s->p = q; s->cap = cap;
    }
    if (n) memcpy(s->p + s->len, p, n);
    s->len += n;
    s->p[s->len] = 0;
    return true;
}

static char *dup(const char *p, size_t n)
{
    char *q = malloc(n + 1);
    if (q) { memcpy(q, p, n); q[n] = 0; }
    return q;
}

static bool space(char c) { return c == ' ' || c == '\t' || c == '\n' || c == '\r'; }
static bool name_char(char c)
{
    return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') ||
           c == '_' || c == '-' || c == '.' || c == ':' || (unsigned char)c >= 0x80;
}
static const char *skip(const char *p, const char *e) { while (p < e && space(*p)) p++; return p; }
static const char *name_end(const char *p, const char *e) { while (p < e && name_char(*p)) p++; return p; }
static const char *find(const char *p, const char *e, const char *what)
{
    size_t n = strlen(what);
    for (; p + n <= e; p++) if (memcmp(p, what, n) == 0) return p;
    return NULL;
}

static bool add_utf8(struct str *s, unsigned long c)
{
    char b[4]; int n;
    if (c == 0 || c > 0x10FFFF || (c >= 0xD800 && c < 0xE000)) c = 0xFFFD;
    if (c < 0x80) { b[0] = c; n = 1; }
    else if (c < 0x800) { b[0] = 0xC0 | c >> 6; b[1] = 0x80 | (c & 63); n = 2; }
    else if (c < 0x10000) { b[0] = 0xE0 | c >> 12; b[1] = 0x80 | (c >> 6 & 63); b[2] = 0x80 | (c & 63); n = 3; }
    else { b[0] = 0xF0 | c >> 18; b[1] = 0x80 | (c >> 12 & 63); b[2] = 0x80 | (c >> 6 & 63); b[3] = 0x80 | (c & 63); n = 4; }
    return add(s, b, n);
}

/* Append [p,e) with references replaced. Declared entities are inserted as
 * plain text, one level deep, so expansion cannot explode. */
static bool expand(XML_Parser x, struct str *out, const char *p, const char *e)
{
    static const struct { const char *n; char c; } std[] =
        { {"lt", '<'}, {"gt", '>'}, {"amp", '&'}, {"quot", '"'}, {"apos", '\''} };
    if (!add(out, "", 0)) return false;
    while (p < e) {
        const char *amp = memchr(p, '&', e - p);
        if (!amp) return add(out, p, e - p);
        if (!add(out, p, amp - p)) return false;
        const char *semi = memchr(amp, ';', e - amp > 64 ? 64 : e - amp);
        if (!semi) { if (!add(out, "&", 1)) return false; p = amp + 1; continue; }
        const char *n = amp + 1; size_t len = semi - n;
        p = semi + 1;
        if (len > 1 && n[0] == '#') {
            unsigned long c = n[1] == 'x' ? strtoul(n + 2, NULL, 16) : strtoul(n + 1, NULL, 10);
            if (!add_utf8(out, c)) return false;
            continue;
        }
        bool done = false;
        for (int i = 0; i < 5 && !done; i++)
            if (strlen(std[i].n) == len && !memcmp(std[i].n, n, len)) { if (!add(out, &std[i].c, 1)) return false; done = true; }
        for (int i = 0; i < x->nent && !done; i++)
            if (strlen(x->ent[i].name) == len && !memcmp(x->ent[i].name, n, len)) {
                if (!add(out, x->ent[i].value, strlen(x->ent[i].value))) return false;
                done = true;
            }
        if (!done && !add(out, amp, p - amp)) return false;
    }
    return true;
}

static const char *lookup(XML_Parser x, const char *prefix, size_t n)
{
    for (size_t i = x->nns; i-- > 0;)
        if (strlen(x->ns[i].prefix) == n && !memcmp(x->ns[i].prefix, prefix, n)) return x->ns[i].uri;
    if (n == 3 && !memcmp(prefix, "xml", 3)) return "http://www.w3.org/XML/1998/namespace";
    return NULL;
}

/* "prefix:local" -> "uri<sep>local" */
static char *resolve(XML_Parser x, const char *name, size_t n, bool attr)
{
    const char *colon = memchr(name, ':', n);
    const char *uri = colon ? lookup(x, name, colon - name) : attr ? NULL : lookup(x, "", 0);
    if (!uri || !*uri) return dup(name, n);
    const char *local = colon ? colon + 1 : name;
    struct str s = {0};
    if (add(&s, uri, strlen(uri)) && add(&s, &x->sep, 1) && add(&s, local, name + n - local)) return s.p;
    free(s.p);
    return NULL;
}

static bool end_element(XML_Parser x)
{
    char *name = x->open[--x->depth];
    x->end(x->user, name);
    free(name);
    while (x->nns && x->ns[x->nns - 1].depth > x->depth) {
        x->nns--;
        free(x->ns[x->nns].prefix); free(x->ns[x->nns].uri);
    }
    return true;
}

static const char *element(XML_Parser x, const char *p, const char *e)
{
    const char *n = p, *ne = name_end(p, e);
    struct { const char *n, *ne; char *v; } at[MAX_ATTRS];
    const char *out[MAX_ATTRS * 2 + 1];
    int count = 0, made = 0; bool empty = false, ok = false;
    char *name = NULL;
    if (ne == n || x->depth == MAX_DEPTH) return NULL;
    p = ne;
    for (;;) {
        p = skip(p, e);
        if (p >= e) goto out;
        if (*p == '>') { p++; break; }
        if (*p == '/' && p + 1 < e && p[1] == '>') { p += 2; empty = true; break; }
        const char *an = p, *ane = name_end(p, e);
        if (ane == an || count == MAX_ATTRS) goto out;
        p = skip(ane, e);
        if (p >= e || *p != '=') goto out;
        p = skip(p + 1, e);
        if (p >= e || (*p != '"' && *p != '\'')) goto out;
        const char *close = memchr(p + 1, *p, e - p - 1);
        if (!close) goto out;
        struct str v = {0};
        if (!expand(x, &v, p + 1, close)) { free(v.p); goto out; }
        at[count].n = an; at[count].ne = ane; at[count++].v = v.p;
        p = close + 1;
    }
    for (int i = 0; i < count; i++) {
        size_t len = at[i].ne - at[i].n;
        bool dflt = len == 5 && !memcmp(at[i].n, "xmlns", 5);
        if (!dflt && !(len > 6 && !memcmp(at[i].n, "xmlns:", 6))) continue;
        if (x->nns == x->cns) {
            size_t cap = x->cns ? x->cns * 2 : 8;
            struct ns *q = realloc(x->ns, cap * sizeof *q);
            if (!q) goto out;
            x->ns = q; x->cns = cap;
        }
        struct ns *s = &x->ns[x->nns];
        s->prefix = dflt ? dup("", 0) : dup(at[i].n + 6, len - 6);
        s->uri = dup(at[i].v, strlen(at[i].v));
        s->depth = x->depth + 1;
        x->nns++;
        if (!s->prefix || !s->uri) goto out;
    }
    for (int i = 0; i < count; i++) {
        size_t len = at[i].ne - at[i].n;
        if (len >= 5 && !memcmp(at[i].n, "xmlns", 5) && (len == 5 || at[i].n[5] == ':')) continue;
        char *r = resolve(x, at[i].n, len, true);
        if (!r) goto out;
        out[made++] = r; out[made++] = at[i].v;
    }
    out[made] = NULL;
    name = resolve(x, n, ne - n, false);
    if (!name) goto out;
    x->open[x->depth++] = name;
    x->start(x->user, name, out);
    if (empty) end_element(x);
    ok = true;
out:
    for (int i = 0; i < made; i += 2) free((char *)out[i]);
    for (int i = 0; i < count; i++) free(at[i].v);
    return ok ? p : NULL;
}

static const char *quoted(const char **p, const char *e, size_t *len)
{
    const char *s = skip(*p, e);
    if (s >= e || (*s != '"' && *s != '\'')) return NULL;
    const char *c = memchr(s + 1, *s, e - s - 1);
    if (!c) return NULL;
    *p = c + 1; *len = c - s - 1;
    return s + 1;
}

static const char *doctype(XML_Parser x, const char *p, const char *e)
{
    p = skip(p, e);
    const char *n = p, *ne = name_end(p, e);
    char *name = dup(n, ne - n), *pub = NULL, *sys = NULL;
    size_t len; const char *q;
    p = skip(ne, e);
    if (e - p > 6 && !memcmp(p, "PUBLIC", 6)) {
        p += 6;
        if ((q = quoted(&p, e, &len))) pub = dup(q, len);
        if ((q = quoted(&p, e, &len))) sys = dup(q, len);
    } else if (e - p > 6 && !memcmp(p, "SYSTEM", 6)) {
        p += 6;
        if ((q = quoted(&p, e, &len))) sys = dup(q, len);
    }
    p = skip(p, e);
    bool subset = p < e && *p == '[';
    if (name && x->doctype) x->doctype(x->user, name, sys, pub, subset);
    free(name); free(pub); free(sys);
    if (subset) {
        for (p++; p < e && *p != ']';) {
            if (e - p > 4 && !memcmp(p, "<!--", 4)) {
                if (!(p = find(p + 4, e, "-->"))) return NULL;
                p += 3;
            } else if (e - p > 8 && !memcmp(p, "<!ENTITY", 8)) {
                p = skip(p + 8, e);
                const char *en = p, *ene = name_end(p, e);
                p = ene;
                q = quoted(&p, e, &len);
                if (q && ene > en && x->nent < MAX_ENTITIES && len <= MAX_ENTITY_LEN) {
                    struct entity *t = &x->ent[x->nent];
                    t->name = dup(en, ene - en); t->value = dup(q, len);
                    if (t->name && t->value) x->nent++; else { free(t->name); free(t->value); }
                }
                if (!(p = memchr(p, '>', e - p))) return NULL;
                p++;
            } else if (*p == '"' || *p == '\'') {
                if (!quoted(&p, e, &len)) return NULL;
            } else p++;
        }
    }
    p = p < e ? memchr(p, '>', e - p) : NULL;
    return p ? p + 1 : NULL;
}

static enum XML_Status run(XML_Parser x)
{
    const char *p = x->doc.p, *e = p + x->doc.len;
    if (x->doc.len >= 3 && !memcmp(p, "\xEF\xBB\xBF", 3)) p += 3;
    bool seen = false;
    while (p < e) {
        if (*p != '<') {
            const char *lt = memchr(p, '<', e - p);
            if (!lt) lt = e;
            if (x->depth > 0) {
                struct str s = {0};
                if (!expand(x, &s, p, lt)) { free(s.p); return XML_STATUS_ERROR; }
                if (s.len) x->text(x->user, s.p, s.len);
                free(s.p);
            }
            p = lt;
        } else if (e - p >= 4 && !memcmp(p, "<!--", 4)) {
            const char *c = find(p + 4, e, "-->");
            if (!c) return XML_STATUS_ERROR;
            char *t = dup(p + 4, c - p - 4);
            if (t && x->comment) x->comment(x->user, t);
            free(t);
            p = c + 3;
        } else if (e - p >= 9 && !memcmp(p, "<![CDATA[", 9)) {
            const char *c = find(p + 9, e, "]]>");
            if (!c || x->depth == 0) return XML_STATUS_ERROR;
            x->cdata_start(x->user);
            if (c > p + 9) x->text(x->user, p + 9, c - p - 9);
            x->cdata_end(x->user);
            p = c + 3;
        } else if (e - p >= 9 && !memcmp(p, "<!DOCTYPE", 9)) {
            if (seen || !(p = doctype(x, p + 9, e))) return XML_STATUS_ERROR;
        } else if (e - p >= 2 && p[1] == '?') {
            if (!(p = find(p + 2, e, "?>"))) return XML_STATUS_ERROR;
            p += 2;
        } else if (e - p >= 2 && p[1] == '/') {
            if (x->depth == 0 || !(p = memchr(p, '>', e - p))) return XML_STATUS_ERROR;
            p++;
            end_element(x);
        } else {
            if (x->depth == 0 && seen) return XML_STATUS_ERROR;
            seen = true;
            if (!(p = element(x, p + 1, e))) return XML_STATUS_ERROR;
        }
    }
    return seen && x->depth == 0 ? XML_STATUS_OK : XML_STATUS_ERROR;
}

XML_Parser XML_ParserCreateNS(const XML_Char *encoding, XML_Char separator)
{
    (void)encoding;
    XML_Parser x = calloc(1, sizeof *x);
    if (x) x->sep = separator;
    return x;
}
void XML_ParserFree(XML_Parser x)
{
    if (!x) return;
    while (x->depth) free(x->open[--x->depth]);
    while (x->nns) { x->nns--; free(x->ns[x->nns].prefix); free(x->ns[x->nns].uri); }
    while (x->nent) { x->nent--; free(x->ent[x->nent].name); free(x->ent[x->nent].value); }
    free(x->ns); free(x->doc.p); free(x);
}
enum XML_Status XML_Parse(XML_Parser x, const char *data, int len, int is_final)
{
    if (len > 0 && !add(&x->doc, data, len)) return XML_STATUS_ERROR;
    if (!is_final) return XML_STATUS_OK;
    return x->doc.p ? run(x) : XML_STATUS_ERROR;
}
XML_Parser XML_ExternalEntityParserCreate(XML_Parser x, const XML_Char *c, const XML_Char *e) { (void)x; (void)c; (void)e; return NULL; }
void XML_SetUserData(XML_Parser x, void *u) { x->user = u; }
void XML_SetElementHandler(XML_Parser x, XML_StartElementHandler s, XML_EndElementHandler e) { x->start = s; x->end = e; }
void XML_SetCdataSectionHandler(XML_Parser x, XML_PlainHandler s, XML_PlainHandler e) { x->cdata_start = s; x->cdata_end = e; }
void XML_SetCharacterDataHandler(XML_Parser x, XML_CharacterDataHandler h) { x->text = h; }
void XML_SetCommentHandler(XML_Parser x, XML_CommentHandler h) { x->comment = h; }
void XML_SetStartDoctypeDeclHandler(XML_Parser x, XML_StartDoctypeDeclHandler h) { x->doctype = h; }
void XML_SetDefaultHandlerExpand(XML_Parser x, XML_CharacterDataHandler h) { (void)x; (void)h; }
void XML_SetExternalEntityRefHandler(XML_Parser x, XML_ExternalEntityRefHandler h) { (void)x; (void)h; }
int XML_SetParamEntityParsing(XML_Parser x, enum XML_ParamEntityParsing p) { (void)x; (void)p; return 1; }
