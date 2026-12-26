/*
 * HTTP and HTTPS fetcher for NetSurf on OxideOS.
 *
 * Takes the place of NetSurf's libcurl fetcher. Everything runs in small
 * non-blocking steps from the fetcher poll, on OxideOS's socket and DNS system
 * calls, with mbedTLS for HTTPS. A server certificate that does not verify
 * ends the fetch before any request is sent, unless the user accepted it.
 */
#include <ctype.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/random.h>
#include <sys/select.h>

#include <mbedtls/base64.h>
#include <mbedtls/ctr_drbg.h>
#include <mbedtls/entropy.h>
#include <mbedtls/ssl.h>
#include <psa/crypto.h>
#include <zlib.h>

#include <libwapcaplet/libwapcaplet.h>
#include <nsutils/time.h>

#include "utils/corestrings.h"
#include "utils/messages.h"
#include "utils/nsoption.h"
#include "utils/nsurl.h"
#include "utils/string.h"
#include "utils/useragent.h"
#include "utils/utils.h"
#include "netsurf/ssl_certs.h"
#include "netsurf/url_db.h"
#include "content/fetch.h"
#include "content/fetchers.h"
#include "content/urldb.h"

#include "oxide_sys.h"
#include "oxide_fetch.h"

#define SYS_SOCKET 41
#define SYS_CONNECT 42
#define SYS_SEND 1406
#define SYS_RECV 1407
#define SYS_CLOSESOCKET 1408
#define EAGAIN_ (-11)
#define DNS_PENDING (-6)

#define CONNECT_TIMEOUT 30000   /* ms, for DNS + connect + TLS */
#define IDLE_TIMEOUT 60000      /* ms without a byte from the server */
#define KEEP_IDLE 20000         /* ms an unused connection is kept */
#define MAX_IDLE 6
#define MAX_HEADERS (256 * 1024)
#define POLL_BYTES (192 * 1024) /* per fetch and poll, so the UI stays alive */

enum { IO_AGAIN = -1, IO_ERROR = -2 };

struct conn {
    long fd;
    bool tls, up;
    char *host;
    uint16_t port;
    uint64_t idle_since;
    mbedtls_ssl_context ssl;
    struct cert_chain *chain;
};

enum phase { P_DNS, P_CONNECT, P_TLS, P_SEND, P_HEAD, P_BODY };
enum chunk { C_SIZE, C_DATA, C_DATA_END, C_TRAILER };
enum end { END_SILENT, END_FINISHED, END_ERROR, END_TIMEOUT, END_CERT, END_TLS };

struct http {
    struct http *next;
    struct fetch *parent;
    nsurl *url;
    char *host;
    uint16_t port;
    bool https, only_2xx, downgrade, has_body, abort, reused, certs_sent;
    char *extra;                /* header lines given by the caller */
    char *body, *body_type;     /* POST data */
    size_t body_len;

    enum phase phase;
    struct conn *c;
    uint64_t started, last_byte, last_progress;

    char *req;
    size_t req_len, req_sent;

    char *head;
    size_t head_len, head_cap;
    long code;
    char *location, *realm;
    bool close, chunked, have_length, got_bytes;
    uint64_t length, received;

    enum chunk chunk;
    uint64_t chunk_left;
    char line[64];
    size_t line_len;

    bool gzip, z_up, z_done, z_raw_tried;
    z_stream z;
};

static struct http *active;
static struct conn *idle[MAX_IDLE];
static int registered;
static bool polling;

static mbedtls_entropy_context entropy;
static mbedtls_ctr_drbg_context drbg;
static mbedtls_x509_crt roots;
static mbedtls_ssl_config config[2];    /* [1]: TLS 1.2 at most */
static int tls_state;                   /* 0 not set up, 1 ready, -1 failed */
static const char *alpn[] = { "http/1.1", NULL };

extern const unsigned char oxide_ca_roots[], oxide_ca_roots_end[];

static uint64_t now_ms(void)
{
    uint64_t t = 0;
    nsu_getmonotonic_ms(&t);
    return t;
}

/* ── Connections ─────────────────────────────────────────────────────────── */

static int bio_send(void *ctx, const unsigned char *buf, size_t len)
{
    long r = oxide_call(SYS_SEND, ((struct conn *)ctx)->fd, (long)buf, len, 0, 0);
    return r >= 0 ? (int)r : r == EAGAIN_ ? MBEDTLS_ERR_SSL_WANT_WRITE : MBEDTLS_ERR_SSL_CONN_EOF;
}

static int bio_recv(void *ctx, unsigned char *buf, size_t len)
{
    long r = oxide_call(SYS_RECV, ((struct conn *)ctx)->fd, (long)buf, len, 0, 0);
    return r >= 0 ? (int)r : r == EAGAIN_ ? MBEDTLS_ERR_SSL_WANT_READ : MBEDTLS_ERR_SSL_CONN_EOF;
}

static void conn_free(struct conn *c)
{
    if (!c) return;
    if (c->tls) {
        if (c->up) mbedtls_ssl_close_notify(&c->ssl);
        mbedtls_ssl_free(&c->ssl);
    }
    if (c->fd >= 0) oxide_call(SYS_CLOSESOCKET, c->fd, 0, 0, 0, 0);
    if (c->chain) cert_chain_free(c->chain);
    free(c->host);
    free(c);
}

static bool tls_again(int r)
{
    return r == MBEDTLS_ERR_SSL_WANT_READ || r == MBEDTLS_ERR_SSL_WANT_WRITE ||
           r == MBEDTLS_ERR_SSL_RECEIVED_NEW_SESSION_TICKET;
}

/* > 0 bytes, 0 end of stream, IO_AGAIN or IO_ERROR */
static long conn_read(struct conn *c, void *buf, size_t len)
{
    if (!c->tls) {
        long r = oxide_call(SYS_RECV, c->fd, (long)buf, len, 0, 0);
        return r >= 0 ? r : r == EAGAIN_ ? IO_AGAIN : IO_ERROR;
    }
    int r;
    do r = mbedtls_ssl_read(&c->ssl, buf, len);
    while (r == MBEDTLS_ERR_SSL_RECEIVED_NEW_SESSION_TICKET);
    if (r >= 0) return r;
    if (tls_again(r)) return IO_AGAIN;
    return r == MBEDTLS_ERR_SSL_PEER_CLOSE_NOTIFY || r == MBEDTLS_ERR_SSL_CONN_EOF ? 0 : IO_ERROR;
}

static long conn_write(struct conn *c, const void *buf, size_t len)
{
    if (!c->tls) {
        long r = oxide_call(SYS_SEND, c->fd, (long)buf, len, 0, 0);
        return r >= 0 ? r : r == EAGAIN_ ? IO_AGAIN : IO_ERROR;
    }
    int r = mbedtls_ssl_write(&c->ssl, buf, len);
    return r >= 0 ? r : tls_again(r) ? IO_AGAIN : IO_ERROR;
}

/* mbedTLS's only source of randomness; it knows getrandom() from glibc alone. */
int mbedtls_hardware_poll(void *data, unsigned char *output, size_t len, size_t *olen);
int mbedtls_hardware_poll(void *data, unsigned char *output, size_t len, size_t *olen)
{
    (void)data;
    ssize_t n = getrandom(output, len, 0);
    *olen = n > 0 ? n : 0;
    return n > 0 ? 0 : MBEDTLS_ERR_ENTROPY_SOURCE_FAILED;
}

static bool tls_setup(void)
{
    if (tls_state) return tls_state > 0;
    tls_state = -1;
    mbedtls_entropy_init(&entropy);
    mbedtls_ctr_drbg_init(&drbg);
    mbedtls_x509_crt_init(&roots);
    if (psa_crypto_init() != PSA_SUCCESS ||
        mbedtls_ctr_drbg_seed(&drbg, mbedtls_entropy_func, &entropy, NULL, 0) != 0)
        return false;
    for (const unsigned char *p = oxide_ca_roots; p + 4 < oxide_ca_roots_end;) {
        /* Each is SEQUENCE with a two-byte length. */
        if (p[0] != 0x30 || p[1] != 0x82) return false;
        size_t n = 4 + (p[2] << 8 | p[3]);
        if (n > (size_t)(oxide_ca_roots_end - p)) return false;
        mbedtls_x509_crt_parse_der_nocopy(&roots, p, n);  /* unsupported ones are left out */
        p += n;
    }
    for (int i = 0; i < 2; i++) {
        mbedtls_ssl_config *s = &config[i];
        mbedtls_ssl_config_init(s);
        if (mbedtls_ssl_config_defaults(s, MBEDTLS_SSL_IS_CLIENT, MBEDTLS_SSL_TRANSPORT_STREAM,
                                        MBEDTLS_SSL_PRESET_DEFAULT) != 0)
            return false;
        /* The handshake runs to the end so that the certificates can be shown;
         * step_tls() then checks the result before anything is sent. */
        mbedtls_ssl_conf_authmode(s, MBEDTLS_SSL_VERIFY_OPTIONAL);
        mbedtls_ssl_conf_ca_chain(s, &roots, NULL);
        mbedtls_ssl_conf_rng(s, mbedtls_ctr_drbg_random, &drbg);
        mbedtls_ssl_conf_min_tls_version(s, MBEDTLS_SSL_VERSION_TLS1_2);
        if (i) mbedtls_ssl_conf_max_tls_version(s, MBEDTLS_SSL_VERSION_TLS1_2);
        mbedtls_ssl_conf_alpn_protocols(s, alpn);
    }
    tls_state = 1;
    return true;
}

static ssl_cert_err cert_error(uint32_t flags, const mbedtls_x509_crt *leaf)
{
    if (flags == 0) return SSL_CERT_ERR_OK;
    if (flags & MBEDTLS_X509_BADCERT_REVOKED) return SSL_CERT_ERR_REVOKED;
    if (flags & MBEDTLS_X509_BADCERT_EXPIRED) return SSL_CERT_ERR_TOO_OLD;
    if (flags & MBEDTLS_X509_BADCERT_FUTURE) return SSL_CERT_ERR_TOO_YOUNG;
    if (flags & MBEDTLS_X509_BADCERT_CN_MISMATCH) return SSL_CERT_ERR_HOSTNAME_MISMATCH;
    if (flags & MBEDTLS_X509_BADCERT_NOT_TRUSTED)
        return leaf && leaf->issuer_raw.len == leaf->subject_raw.len &&
                       !memcmp(leaf->issuer_raw.p, leaf->subject_raw.p, leaf->subject_raw.len)
                   ? SSL_CERT_ERR_SELF_SIGNED : SSL_CERT_ERR_BAD_ISSUER;
    return SSL_CERT_ERR_UNKNOWN;
}

/* Keep the server's certificates for NetSurf's "page info". */
static void store_chain(struct conn *c, uint32_t flags)
{
    struct cert_chain tmp;
    const mbedtls_x509_crt *leaf = mbedtls_ssl_get_peer_cert(&c->ssl), *x = leaf;
    memset(&tmp, 0, sizeof tmp);
    for (; x && tmp.depth < MAX_CERT_DEPTH; x = x->next, tmp.depth++) {
        tmp.certs[tmp.depth].err = tmp.depth ? SSL_CERT_ERR_OK : cert_error(flags, leaf);
        tmp.certs[tmp.depth].der = x->raw.p;
        tmp.certs[tmp.depth].der_length = x->raw.len;
    }
    if (tmp.depth && cert_chain_dup(&tmp, &c->chain) != NSERROR_OK) c->chain = NULL;
}

static struct conn *take_idle(const struct http *f)
{
    struct conn *found = NULL;
    uint64_t now = now_ms();
    for (int i = 0; i < MAX_IDLE; i++) {
        struct conn *c = idle[i];
        if (!c) continue;
        if (now - c->idle_since > KEEP_IDLE) {
            conn_free(c);
            idle[i] = NULL;
        } else if (!found && c->port == f->port && c->tls == f->https && !strcmp(c->host, f->host)) {
            found = c;
            idle[i] = NULL;
        }
    }
    return found;
}

static void put_idle(struct conn *c)
{
    int slot = 0;
    for (int i = 0; i < MAX_IDLE; i++) {
        if (!idle[i]) { slot = i; break; }
        if (idle[i]->idle_since < idle[slot]->idle_since) slot = i;
    }
    conn_free(idle[slot]);
    c->idle_since = now_ms();
    idle[slot] = c;
}

/* ── DNS, with a small cache ─────────────────────────────────────────────── */

static struct { char host[256]; uint32_t ip; uint64_t at; } names[32];

static long lookup(const char *host, uint32_t *ip)
{
    uint64_t now = now_ms();
    int slot = 0;
    size_t len = strlen(host);
    if (len == 0 || len > 253) return IO_ERROR;
    for (int i = 0; i < 32; i++) {
        if (names[i].ip && now - names[i].at < 300000 && !strcmp(names[i].host, host)) {
            *ip = names[i].ip;
            return 0;
        }
        if (names[i].at < names[slot].at) slot = i;
    }
    long r = oxide_call(OXIDE_DNS_RESOLVE, (long)host, len, 0, 0, 0);
    if (r == DNS_PENDING || r == EAGAIN_) return IO_AGAIN;
    if (r <= 0) return IO_ERROR;
    strcpy(names[slot].host, host);
    names[slot].ip = *ip = (uint32_t)r;
    names[slot].at = now;
    return 0;
}

/* ── Building the request ────────────────────────────────────────────────── */

struct buf { char *p; size_t len, cap; bool bad; };

static void put(struct buf *b, const void *p, size_t n)
{
    if (b->bad) return;
    if (b->len + n + 1 > b->cap) {
        size_t cap = (b->len + n + 1) * 2;
        char *q = realloc(b->p, cap);
        if (!q) { b->bad = true; return; }
        b->p = q;
        b->cap = cap;
    }
    if (n) memcpy(b->p + b->len, p, n);
    b->len += n;
    b->p[b->len] = 0;
}
static void puts_(struct buf *b, const char *s) { put(b, s, strlen(s)); }

/* A name inside a quoted parameter: no quotes and no line ends. */
static void put_quoted(struct buf *b, const char *s)
{
    for (; *s; s++) {
        if (*s == '"') puts_(b, "%22");
        else if (*s == '\r') puts_(b, "%0D");
        else if (*s == '\n') puts_(b, "%0A");
        else put(b, s, 1);
    }
}

static bool multipart(struct http *f, const struct fetch_multipart_data *m)
{
    struct buf b = {0};
    char mark[48];
    unsigned long long t = now_ms();
    snprintf(mark, sizeof mark, "----OxideOSForm%016llx%08x", t * 0x9E3779B97F4A7C15ull, (unsigned)rand());
    for (; m; m = m->next) {
        puts_(&b, "--"); puts_(&b, mark);
        puts_(&b, "\r\nContent-Disposition: form-data; name=\"");
        put_quoted(&b, m->name);
        puts_(&b, "\"");
        if (m->file) {
            const char *leaf = strrchr(m->value, '/');
            puts_(&b, "; filename=\"");
            put_quoted(&b, leaf ? leaf + 1 : m->value);
            puts_(&b, "\"\r\nContent-Type: application/octet-stream\r\n\r\n");
            if (m->value[0]) {
                char chunk[4096];
                size_t n;
                FILE *in = fopen(m->rawfile, "rb");
                if (!in) { free(b.p); return false; }
                while ((n = fread(chunk, 1, sizeof chunk, in)) > 0) put(&b, chunk, n);
                fclose(in);
            }
        } else {
            puts_(&b, "\r\n\r\n");
            puts_(&b, m->value);
        }
        puts_(&b, "\r\n");
    }
    puts_(&b, "--"); puts_(&b, mark); puts_(&b, "--\r\n");
    if (b.bad) { free(b.p); return false; }
    f->body = b.p;
    f->body_len = b.len;
    char type[128];
    snprintf(type, sizeof type, "multipart/form-data; boundary=%s", mark);
    f->body_type = strdup(type);
    return f->body_type != NULL;
}

static bool build_request(struct http *f)
{
    struct buf b = {0};
    char *path = NULL, *cookie, tmp[64];
    size_t path_len = 0;
    const char *auth, *lang = nsoption_charp(accept_language);

    if (nsurl_get(f->url, NSURL_PATH | NSURL_QUERY, &path, &path_len) != NSERROR_OK) path = NULL;
    puts_(&b, f->has_body ? "POST " : "GET ");
    if (!path || path[0] != '/') puts_(&b, "/");
    if (path) puts_(&b, path);
    free(path);
    puts_(&b, " HTTP/1.1\r\nHost: ");
    puts_(&b, f->host);
    if (f->port != (f->https ? 443 : 80)) {
        snprintf(tmp, sizeof tmp, ":%u", f->port);
        puts_(&b, tmp);
    }
    puts_(&b, "\r\nUser-Agent: ");
    puts_(&b, user_agent_string());
    puts_(&b, "\r\nAccept: */*\r\nAccept-Encoding: gzip, deflate\r\nConnection: keep-alive\r\n");
    if (lang && lang[0]) {
        puts_(&b, "Accept-Language: "); puts_(&b, lang); puts_(&b, ", *;q=0.1\r\n");
    }
    if (nsoption_bool(do_not_track)) puts_(&b, "DNT: 1\r\n");
    if ((cookie = urldb_get_cookie(f->url, true))) {
        puts_(&b, "Cookie: "); puts_(&b, cookie); puts_(&b, "\r\n");
        free(cookie);
    }
    if ((auth = urldb_get_auth_details(f->url, NULL))) {
        size_t n = strlen(auth), out = 0;
        unsigned char *enc = malloc(n * 2 + 8);
        if (enc && mbedtls_base64_encode(enc, n * 2 + 8, &out, (const unsigned char *)auth, n) == 0) {
            puts_(&b, "Authorization: Basic "); put(&b, enc, out); puts_(&b, "\r\n");
        }
        free(enc);
    }
    if (f->extra) puts_(&b, f->extra);
    if (f->has_body) {
        puts_(&b, "Content-Type: "); puts_(&b, f->body_type);
        snprintf(tmp, sizeof tmp, "\r\nContent-Length: %zu\r\n", f->body_len);
        puts_(&b, tmp);
    }
    puts_(&b, "\r\n");
    if (f->has_body) put(&b, f->body, f->body_len);
    if (b.bad) { free(b.p); return false; }
    free(f->req);
    f->req = b.p;
    f->req_len = b.len;
    f->req_sent = 0;
    return true;
}

/* ── Fetch life cycle ────────────────────────────────────────────────────── */

static void http_free(void *vf)
{
    struct http *f = vf;
    conn_free(f->c);
    if (f->z_up) inflateEnd(&f->z);
    if (f->url) nsurl_unref(f->url);
    free(f->host); free(f->extra); free(f->body); free(f->body_type);
    free(f->req); free(f->head); free(f->location); free(f->realm);
    free(f);
}

static void unlink_fetch(struct http *f)
{
    for (struct http **p = &active; *p; p = &(*p)->next)
        if (*p == f) { *p = f->next; f->next = NULL; return; }
}

static void end_fetch(struct http *f, enum end how, const char *why)
{
    fetch_msg msg;
    memset(&msg, 0, sizeof msg);
    unlink_fetch(f);
    fetch_remove_from_queues(f->parent);
    if (!f->abort) {
        switch (how) {
        case END_SILENT: break;
        case END_FINISHED: msg.type = FETCH_FINISHED; break;
        case END_ERROR: msg.type = FETCH_ERROR; msg.data.error = why; break;
        case END_TIMEOUT: msg.type = FETCH_TIMEDOUT; msg.data.error = why; break;
        case END_CERT: msg.type = FETCH_CERT_ERR; break;
        case END_TLS: msg.type = FETCH_SSL_ERR; break;
        }
        if (how != END_SILENT) fetch_send_callback(&msg, f->parent);
    }
    fetch_free(f->parent);
}

static void send_certs(struct http *f)
{
    fetch_msg msg;
    if (f->certs_sent || !f->c || !f->c->chain) return;
    f->certs_sent = true;
    msg.type = FETCH_CERTS;
    msg.data.chain = f->c->chain;
    fetch_send_callback(&msg, f->parent);
}

/* The response is complete: keep the connection if it can be used again. */
static void finish(struct http *f)
{
    if (!f->close && f->c && (f->have_length || f->chunked)) {
        put_idle(f->c);
        f->c = NULL;
    }
    end_fetch(f, END_FINISHED, NULL);
}

static void progress(struct http *f)
{
    static char text[256];
    uint64_t now = now_ms();
    fetch_msg msg;
    if (now - f->last_progress < 500) return;
    f->last_progress = now;
    if (f->have_length)
        snprintf(text, sizeof text, messages_get("Progress"), human_friendly_bytesize(f->received),
                 human_friendly_bytesize(f->length));
    else
        snprintf(text, sizeof text, messages_get("ProgressU"), human_friendly_bytesize(f->received));
    msg.type = FETCH_PROGRESS;
    msg.data.progress = text;
    fetch_send_callback(&msg, f->parent);
}

/* ── Response ────────────────────────────────────────────────────────────── */

static void send_data(struct http *f, const void *p, size_t n)
{
    fetch_msg msg;
    if (n == 0 || f->abort) return;
    msg.type = FETCH_DATA;
    msg.data.header_or_data.buf = p;
    msg.data.header_or_data.len = n;
    fetch_send_callback(&msg, f->parent);
}

/* Transfer-decoded bytes; undo gzip or deflate. False on corrupt data. */
static bool content(struct http *f, const unsigned char *p, size_t n)
{
    static unsigned char out[64 * 1024];
    if (!f->gzip) { send_data(f, p, n); return true; }
    if (f->z_done) return true;
    if (!f->z_up) {
        if (inflateInit2(&f->z, 15 + 32) != Z_OK) return false;
        f->z_up = true;
    }
    bool first = f->z.total_in == 0;
    f->z.next_in = (unsigned char *)p;
    f->z.avail_in = n;
    do {
        f->z.next_out = out;
        f->z.avail_out = sizeof out;
        int r = inflate(&f->z, Z_NO_FLUSH);
        if (r == Z_DATA_ERROR && first && !f->z_raw_tried) {
            /* Some servers send "deflate" without the zlib wrapper. */
            f->z_raw_tried = true;
            if (inflateReset2(&f->z, -15) != Z_OK) return false;
            f->z.next_in = (unsigned char *)p;
            f->z.avail_in = n;
            f->z.avail_out = 0;
            continue;
        }
        if (r != Z_OK && r != Z_STREAM_END && r != Z_BUF_ERROR) return false;
        send_data(f, out, sizeof out - f->z.avail_out);
        if (r == Z_STREAM_END) { f->z_done = true; break; }
        if (r == Z_BUF_ERROR) break;
    } while (!f->abort && (f->z.avail_in || f->z.avail_out == 0));
    return true;
}

/* Bytes of the message body. 1: message complete, 0: more to come, -1: bad */
static int body(struct http *f, const unsigned char *p, size_t n)
{
    f->received += n;
    if (!f->chunked) {
        if (f->have_length) {
            uint64_t left = f->length - (f->received - n);
            if (n > left) { n = left; f->close = true; }
        }
        if (!content(f, p, n)) return -1;
        return f->have_length && f->received >= f->length;
    }
    while (n && !f->abort) {
        if (f->chunk == C_DATA) {
            size_t take = n < f->chunk_left ? n : f->chunk_left;
            if (!content(f, p, take)) return -1;
            p += take; n -= take;
            if (!(f->chunk_left -= take)) { f->chunk = C_DATA_END; f->line_len = 0; }
            continue;
        }
        /* The other parts are lines; only the start of a long one matters. */
        char c = *p++;
        n--;
        if (c != '\n') {
            if (f->line_len < sizeof f->line - 1) f->line[f->line_len++] = c;
            continue;
        }
        f->line[f->line_len] = 0;
        bool empty = f->line_len == 0 || f->line[0] == '\r';
        f->line_len = 0;
        if (f->chunk == C_DATA_END) {
            if (!empty) return -1;
            f->chunk = C_SIZE;
        } else if (f->chunk == C_SIZE) {
            char *end;
            if (!isxdigit((unsigned char)f->line[0])) return -1;
            f->chunk_left = strtoull(f->line, &end, 16);
            f->chunk = f->chunk_left ? C_DATA : C_TRAILER;
        } else if (empty) {
            if (n) f->close = true;
            return 1;
        }
    }
    return 0;
}

static const char *value(const char *line, const char *name)
{
    size_t n = strlen(name);
    if (strncasecmp(line, name, n) || line[n] != ':') return NULL;
    for (line += n + 1; *line == ' ' || *line == '\t'; line++);
    return line;
}

static char *copy_value(const char *v)
{
    size_t n = strcspn(v, "\r\n");
    while (n && (v[n - 1] == ' ' || v[n - 1] == '\t')) n--;
    return strndup(v, n);
}

static void header(struct http *f, const char *line, size_t len)
{
    fetch_msg msg;
    const char *v;
    msg.type = FETCH_HEADER;
    msg.data.header_or_data.buf = (const uint8_t *)line;
    msg.data.header_or_data.len = len;
    fetch_send_callback(&msg, f->parent);
    if (f->abort) return;

    if ((v = value(line, "Location"))) {
        free(f->location);
        f->location = copy_value(v);
    } else if ((v = value(line, "Content-Length"))) {
        if (isdigit((unsigned char)*v)) { f->length = strtoull(v, NULL, 10); f->have_length = true; }
    } else if ((v = value(line, "Transfer-Encoding"))) {
        if (strcasestr(v, "chunked")) f->chunked = true;
    } else if ((v = value(line, "Content-Encoding"))) {
        if (strcasestr(v, "gzip") || strcasestr(v, "deflate")) f->gzip = true;
    } else if ((v = value(line, "Connection"))) {
        if (strcasestr(v, "close")) f->close = true;
        else if (strcasestr(v, "keep-alive")) f->close = false;
    } else if ((v = value(line, "Set-Cookie"))) {
        fetch_set_cookie(f->parent, v);
    } else if ((v = value(line, "WWW-Authenticate")) && !f->realm) {
        const char *r = strcasestr(v, "realm=\"");
        if (r) { r += 7; f->realm = strndup(r, strcspn(r, "\"\r\n")); }
    }
}

/* All headers are in. True if that ended the fetch. */
static bool headers_done(struct http *f)
{
    fetch_msg msg;
    memset(&msg, 0, sizeof msg);
    fetch_set_http_code(f->parent, f->code);
    if (f->chunked) f->have_length = false;
    if (f->abort) {
        ;
    } else if (f->code == 304 && !f->has_body) {
        msg.type = FETCH_NOTMODIFIED;
    } else if (f->code >= 300 && f->code < 400 && f->location) {
        msg.type = FETCH_REDIRECT;
        msg.data.redirect = f->location;
    } else if (f->code == 401) {
        msg.type = FETCH_AUTH;
        msg.data.auth.realm = f->realm;
    } else if (f->only_2xx && (f->code < 200 || f->code > 299)) {
        msg.type = FETCH_ERROR;
        msg.data.error = messages_get("Not2xx");
    } else {
        return false;
    }
    /* A reply that has no body leaves the connection ready for the next. */
    if (!f->abort && !f->close && (f->code == 304 || (f->have_length && f->length == 0)) &&
        f->head_len == 0) {
        put_idle(f->c);
        f->c = NULL;
    }
    if (!f->abort) fetch_send_callback(&msg, f->parent);
    end_fetch(f, END_SILENT, NULL);
    return true;
}

/* Take complete header lines out of f->head.
 * 1: headers complete, 0: need more, -1: not HTTP */
static int parse_head(struct http *f)
{
    size_t at = 0;
    int result = 0;
    while (!f->abort) {
        char *line = f->head + at, *nl = memchr(line, '\n', f->head_len - at);
        if (!nl) break;
        size_t len = nl + 1 - line;
        if (f->code == 0) {
            int major, minor, code;
            char first[64];
            snprintf(first, sizeof first, "%.*s", (int)(len < 63 ? len : 63), line);
            if (sscanf(first, "HTTP/%d.%d %d", &major, &minor, &code) != 3 || code < 100) return -1;
            f->code = code;
            f->close = major == 1 && minor == 0;
        }
        at += len;
        if (len == 1 || (len == 2 && line[0] == '\r')) {
            if (f->code / 100 == 1 && f->code != 101) { f->code = 0; continue; }
            result = 1;
            break;
        }
        char saved = nl[1];     /* one spare byte is always allocated */
        nl[1] = 0;
        header(f, line, len);
        nl[1] = saved;
    }
    memmove(f->head, f->head + at, f->head_len - at);
    f->head_len -= at;
    return result;
}

/* ── The state machine. False: nothing more to do in this poll. ──────────── */

static void restart(struct http *f)
{
    conn_free(f->c);
    f->c = NULL;
    f->reused = false;
    free(f->req);
    f->req = NULL;
    f->phase = P_DNS;
    f->started = now_ms();
}

static bool step_dns(struct http *f)
{
    if (!f->has_body && (f->c = take_idle(f))) {
        f->reused = true;
        f->phase = P_SEND;
        return true;
    }
    uint32_t ip;
    long r = lookup(f->host, &ip);
    if (r == IO_AGAIN) return false;
    if (r < 0) { end_fetch(f, END_ERROR, "The site's address could not be found (DNS lookup failed)"); return false; }

    if (f->https && !tls_setup()) { end_fetch(f, END_ERROR, "Secure connections could not be set up"); return false; }
    long fd = oxide_call(SYS_SOCKET, 2, 1, 0, 0, 0);
    if (fd < 0) {
        /* All sockets are in use: give up a kept one and try again later. */
        for (int i = 0; i < MAX_IDLE; i++)
            if (idle[i]) { conn_free(idle[i]); idle[i] = NULL; break; }
        return false;
    }
    struct conn *c = calloc(1, sizeof *c);
    if (!c) { oxide_call(SYS_CLOSESOCKET, fd, 0, 0, 0, 0); end_fetch(f, END_ERROR, "Out of memory"); return false; }
    c->fd = fd;
    c->port = f->port;
    c->host = strdup(f->host);
    f->c = c;
    if (f->https) {
        mbedtls_ssl_init(&c->ssl);
        c->tls = true;
        if (!c->host || mbedtls_ssl_setup(&c->ssl, &config[f->downgrade]) != 0 ||
            mbedtls_ssl_set_hostname(&c->ssl, f->host) != 0) {
            end_fetch(f, END_ERROR, "Secure connections could not be set up");
            return false;
        }
        mbedtls_ssl_set_bio(&c->ssl, c, bio_send, bio_recv, NULL);
    }
    unsigned char addr[16] = { 2, 0, f->port >> 8, f->port & 255 };
    memcpy(addr + 4, &ip, 4);
    if (oxide_call(SYS_CONNECT, fd, (long)addr, sizeof addr, 0, 0) < 0) {
        end_fetch(f, END_ERROR, "Could not connect to the site");
        return false;
    }
    f->phase = P_CONNECT;
    return true;
}

static bool step_connect(struct http *f)
{
    char none = 0;
    long r = oxide_call(SYS_SEND, f->c->fd, (long)&none, 0, 0, 0);
    if (r == EAGAIN_) return false;
    if (r < 0) { end_fetch(f, END_ERROR, "Could not connect to the site"); return false; }
    f->phase = f->https ? P_TLS : P_SEND;
    return true;
}

static bool step_tls(struct http *f)
{
    int r = mbedtls_ssl_handshake(&f->c->ssl);
    if (tls_again(r)) return false;
    uint32_t flags = r == 0 || r == MBEDTLS_ERR_X509_CERT_VERIFY_FAILED
                         ? mbedtls_ssl_get_verify_result(&f->c->ssl) : 0;
    if (r != 0 && r != MBEDTLS_ERR_X509_CERT_VERIFY_FAILED) {
        /* FETCH_SSL_ERR makes NetSurf try once more with TLS 1.2. */
        end_fetch(f, END_TLS, NULL);
        return false;
    }
    store_chain(f->c, flags);
    send_certs(f);
    if (r != 0 || (flags != 0 && !urldb_get_cert_permissions(f->url))) {
        end_fetch(f, END_CERT, NULL);
        return false;
    }
    f->c->up = true;
    f->phase = P_SEND;
    return true;
}

static bool step_send(struct http *f)
{
    if (!f->req && !build_request(f)) { end_fetch(f, END_ERROR, "Out of memory"); return false; }
    send_certs(f);
    while (f->req_sent < f->req_len) {
        size_t n = f->req_len - f->req_sent;
        long r = conn_write(f->c, f->req + f->req_sent, n < 16384 ? n : 16384);
        if (r == IO_AGAIN) return false;
        if (r < 0) {
            if (f->reused) { restart(f); return true; }
            end_fetch(f, END_ERROR, "The connection was lost");
            return false;
        }
        f->req_sent += r;
        f->last_byte = now_ms();
    }
    f->phase = P_HEAD;
    return true;
}

static bool step_receive(struct http *f, size_t *budget)
{
    static unsigned char in[32 * 1024];
    long n = conn_read(f->c, in, sizeof in);
    if (n == IO_AGAIN) return false;
    if (n <= 0) {
        if (f->reused && !f->got_bytes) { restart(f); return true; }
        if (f->phase == P_BODY) {
            /* Without a length the end of the stream is the end of the page;
             * otherwise show what arrived. */
            f->close = true;
            finish(f);
        } else {
            end_fetch(f, END_ERROR, "The site closed the connection without an answer");
        }
        return false;
    }
    f->got_bytes = true;
    f->last_byte = now_ms();
    *budget = (size_t)n >= *budget ? 0 : *budget - n;

    const unsigned char *p = in;
    if (f->phase == P_HEAD) {
        if (f->head_len + n + 2 > f->head_cap) {
            size_t cap = f->head_len + n + 4096;
            char *q = cap <= MAX_HEADERS + sizeof in ? realloc(f->head, cap) : NULL;
            if (!q) { end_fetch(f, END_ERROR, "The site's answer is too long"); return false; }
            f->head = q;
            f->head_cap = cap;
        }
        memcpy(f->head + f->head_len, in, n);
        f->head_len += n;
        int r = parse_head(f);
        if (r < 0) { end_fetch(f, END_ERROR, "The site's answer is not HTTP"); return false; }
        if (f->abort) { end_fetch(f, END_SILENT, NULL); return false; }
        if (r == 0) return true;
        if (headers_done(f)) return false;
        f->phase = P_BODY;
        p = (unsigned char *)f->head;
        n = f->head_len;
        if (f->code == 204 || f->code == 304) { f->have_length = true; f->length = 0; f->chunked = false; }
        if (f->have_length && f->length == 0) { if (n) f->close = true; finish(f); return false; }
        if (n == 0) return true;
    }
    int r = body(f, p, n);
    if (f->abort) { end_fetch(f, END_SILENT, NULL); return false; }
    if (r != 0) { if (r < 0) f->close = true; finish(f); return false; }
    progress(f);
    if (f->abort) { end_fetch(f, END_SILENT, NULL); return false; }
    return true;
}

static void run(struct http *f)
{
    size_t budget = POLL_BYTES;
    uint64_t now = now_ms();
    if (f->phase <= P_TLS && now - f->started > CONNECT_TIMEOUT) {
        end_fetch(f, END_TIMEOUT, "The site did not answer in time");
        return;
    }
    if (f->phase > P_TLS && f->last_byte && now - f->last_byte > IDLE_TIMEOUT) {
        end_fetch(f, END_TIMEOUT, "The site stopped answering");
        return;
    }
    /* Every step returns false after ending the fetch, so f is still valid. */
    for (bool more = true; more && budget;) {
        switch (f->phase) {
        case P_DNS: more = step_dns(f); break;
        case P_CONNECT: more = step_connect(f); break;
        case P_TLS: more = step_tls(f); break;
        case P_SEND: more = step_send(f); break;
        case P_HEAD:
        case P_BODY: more = step_receive(f, &budget); break;
        }
    }
}

/* ── NetSurf's fetcher interface ─────────────────────────────────────────── */

static bool http_initialise(lwc_string *scheme) { (void)scheme; registered++; return true; }

static void http_finalise(lwc_string *scheme)
{
    (void)scheme;
    if (--registered) return;
    for (int i = 0; i < MAX_IDLE; i++) { conn_free(idle[i]); idle[i] = NULL; }
}

static bool http_acceptable(const nsurl *url) { return nsurl_has_component(url, NSURL_HOST); }

static void *http_setup(struct fetch *parent, nsurl *url, bool only_2xx, bool downgrade_tls,
                        const char *post_urlenc, const struct fetch_multipart_data *post_multipart,
                        const char **headers)
{
    struct http *f = calloc(1, sizeof *f);
    lwc_string *s;
    struct buf extra = {0};
    bool same = false;
    if (!f) return NULL;
    f->parent = parent;
    f->url = nsurl_ref(url);
    f->only_2xx = only_2xx;
    f->downgrade = downgrade_tls;
    if (!(s = nsurl_get_component(url, NSURL_SCHEME))) goto bad;
    f->https = lwc_string_isequal(s, corestring_lwc_https, &same) == lwc_error_ok && same;
    lwc_string_unref(s);
    if (!(s = nsurl_get_component(url, NSURL_HOST))) goto bad;
    f->host = strndup(lwc_string_data(s), lwc_string_length(s));
    lwc_string_unref(s);
    f->port = f->https ? 443 : 80;
    if ((s = nsurl_get_component(url, NSURL_PORT))) {
        unsigned long p = strtoul(lwc_string_data(s), NULL, 10);
        if (p > 0 && p < 65536) f->port = p;
        lwc_string_unref(s);
    }
    for (int i = 0; headers[i]; i++) { puts_(&extra, headers[i]); puts_(&extra, "\r\n"); }
    f->extra = extra.p;
    if (post_urlenc) {
        f->has_body = true;
        f->body = strdup(post_urlenc);
        f->body_type = strdup("application/x-www-form-urlencoded");
        if (!f->body || !f->body_type) goto bad;
        f->body_len = strlen(f->body);
    } else if (post_multipart) {
        f->has_body = true;
        if (!multipart(f, post_multipart)) goto bad;
    }
    if (!f->host || extra.bad) goto bad;
    return f;
bad:
    http_free(f);
    return NULL;
}

static bool http_start(void *vf)
{
    struct http *f = vf, **p = &active;
    f->started = now_ms();
    while (*p) p = &(*p)->next;
    *p = f;
    return true;
}

static void http_abort(void *vf)
{
    struct http *f = vf;
    f->abort = true;
    /* While polling, the loop may be using it: it is ended there. */
    if (!polling) end_fetch(f, END_SILENT, NULL);
}

static void http_poll(lwc_string *scheme)
{
    (void)scheme;
    if (polling) return;
    polling = true;
    for (struct http *f = active, *next; f; f = next) {
        next = f->next;         /* only f itself can leave the list here */
        if (f->abort) end_fetch(f, END_SILENT, NULL);
        else run(f);
    }
    polling = false;
}

static int http_fdset(lwc_string *scheme, fd_set *r, fd_set *w, fd_set *e)
{
    (void)scheme; (void)r; (void)w; (void)e;
    return -1;                  /* polled every 10 ms */
}

nserror oxide_fetch_register(void)
{
    const struct fetcher_operation_table ops = {
        .initialise = http_initialise,
        .acceptable = http_acceptable,
        .setup = http_setup,
        .start = http_start,
        .abort = http_abort,
        .free = http_free,
        .poll = http_poll,
        .fdset = http_fdset,
        .finalise = http_finalise,
    };
    nserror r = fetcher_add(lwc_string_ref(corestring_lwc_http), &ops);
    return r == NSERROR_OK ? fetcher_add(lwc_string_ref(corestring_lwc_https), &ops) : r;
}

char *oxide_address(const char *typed)
{
    static const char search[] = "https://html.duckduckgo.com/html/?q=";
    while (*typed == ' ') typed++;
    size_t len = strlen(typed);
    while (len && typed[len - 1] == ' ') len--;
    char *out = len ? malloc(sizeof search + len * 3) : NULL;
    if (!out) return NULL;

    size_t host = strcspn(typed, ":/?# ");
    if (host > len) host = len;
    bool words = memchr(typed, ' ', len) != NULL;
    bool local = host == 9 && strncasecmp(typed, "localhost", 9) == 0;
    bool number = strspn(typed, "0123456789.") >= host && memchr(typed, '.', host);
    static const char *const schemes[] = { "about:", "data:", "file:", "resource:", "javascript:" };
    for (size_t i = 0; i < sizeof schemes / sizeof *schemes; i++)
        if (strncasecmp(typed, schemes[i], strlen(schemes[i])) == 0) goto as_is;
    if (strncmp(typed + host, "://", 3) == 0) goto as_is;
    if (!words && typed[0] == '/') { sprintf(out, "file://%.*s", (int)len, typed); return out; }
    if (!words && (local || (host && memchr(typed, '.', host) && typed[host - 1] != '.'))) {
        /* Machines named by number or on this one seldom have certificates. */
        sprintf(out, "%s%.*s", local || number ? "http://" : "https://", (int)len, typed);
        return out;
    }

    char *p = out + sprintf(out, "%s", search);
    for (size_t i = 0; i < len; i++) {
        unsigned char c = typed[i];
        if (isalnum(c)) *p++ = c;
        else if (c == ' ') *p++ = '+';
        else p += sprintf(p, "%%%02X", c);
    }
    *p = 0;
    return out;

as_is:
    memcpy(out, typed, len);
    out[len] = 0;
    return out;
}
