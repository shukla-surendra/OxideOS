//! URLs, TCP, TLS 1.3 and a small HTTP/1.1 client.
//!
//! Everything here is blocking; the browser runs it in a forked child so the
//! window stays responsive.
//!
//! # HTTPS
//!
//! `https://` goes through `embedded-tls` (TLS 1.3, AES-128-GCM-SHA256, P-256
//! key exchange). `certs.rs` verifies the server's certificate.

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use embedded_io::{ErrorKind, ErrorType, Read, Write};
use embedded_tls::blocking::{
    Aes128GcmSha256, TlsConfig, TlsConnection, TlsContext, TlsError,
};
use oxide_rt::{
    close_socket, connect, dns_resolve, get_time, getpid, recv, send, sleep_ms, socket,
    SockAddrIn, AF_INET, SOCK_STREAM,
};
use rand_chacha::ChaCha20Rng;
use rand_core::SeedableRng;

/// Largest response we keep (headers + body).
pub const MAX_RESPONSE: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 8;
/// Timer ticks are 10 ms.
const TICKS_PER_SEC: u64 = 100;
const CONNECT_TIMEOUT_S: u64 = 12;
const IDLE_TIMEOUT_S: u64 = 15;
/// A connection that gives less than so many bytes in so many seconds of waiting
/// is as good as dead, even if a few bytes come now and then.
const SLOW_S: u64 = 30;
const SLOW_BYTES: usize = 30 * 1024;
/// How often something is tried without getting any further.
const TRIES: u32 = 4;

pub const USER_AGENT: &str = "Mozilla/5.0 (OxideOS; x86_64) OxideBrowser/0.2";

// ── URLs ──────────────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct Url {
    pub https: bool,
    pub host: String,
    pub port: u16,
    /// Path plus query, always starting with '/'. Fragment stripped.
    pub path: String,
}

impl Url {
    pub fn default_port(&self) -> bool {
        self.port == if self.https { 443 } else { 80 }
    }

    /// `scheme://host[:port]`
    pub fn origin(&self) -> String {
        let scheme = if self.https { "https" } else { "http" };
        if self.default_port() {
            format!("{}://{}", scheme, self.host)
        } else {
            format!("{}://{}:{}", scheme, self.host, self.port)
        }
    }

    pub fn to_string(&self) -> String {
        format!("{}{}", self.origin(), self.path)
    }
}

/// Parse an absolute URL. A missing scheme means `http://`.
pub fn parse_url(url: &str) -> Option<Url> {
    let url = url.trim();
    let (https, rest) = if let Some(r) = strip_prefix_ci(url, "https://") {
        (true, r)
    } else if let Some(r) = strip_prefix_ci(url, "http://") {
        (false, r)
    } else if url.contains("://") {
        return None;
    } else {
        (false, url)
    };

    let end = rest.find(|c| c == '/' || c == '?' || c == '#').unwrap_or(rest.len());
    let mut authority = &rest[..end];
    let mut path = &rest[end..];
    // Drop userinfo (`user:pass@host`).
    if let Some(at) = authority.rfind('@') {
        authority = &authority[at + 1..];
    }
    if let Some(h) = path.find('#') {
        path = &path[..h];
    }

    let default = if https { 443 } else { 80 };
    let (host, port) = match authority.rfind(':') {
        Some(i) => (&authority[..i], authority[i + 1..].parse::<u16>().unwrap_or(default)),
        None => (authority, default),
    };
    if host.is_empty() {
        return None;
    }

    let mut p = String::new();
    if !path.starts_with('/') {
        p.push('/');
    }
    p.push_str(path);
    Some(Url { https, host: host.to_ascii_lowercase(), port, path: p })
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    // `get` rather than indexing: `s` may have a multi-byte character
    // straddling `prefix.len()` (e.g. an href starting "ht–").
    match s.get(..prefix.len()) {
        Some(head) if head.eq_ignore_ascii_case(prefix) => Some(&s[prefix.len()..]),
        _ => None,
    }
}

/// Resolve `href` against the absolute URL `base` (RFC 3986, simplified).
pub fn resolve_url(href: &str, base: &str) -> String {
    let href = href.trim();
    if strip_prefix_ci(href, "http://").is_some() || strip_prefix_ci(href, "https://").is_some() {
        return href.to_string();
    }
    let Some(b) = parse_url(base) else { return href.to_string() };
    if href.is_empty() || href.starts_with('#') {
        return b.to_string();
    }
    if let Some(rest) = href.strip_prefix("//") {
        return format!("{}://{}", if b.https { "https" } else { "http" }, rest);
    }
    if href.starts_with('/') {
        return format!("{}{}", b.origin(), normalize_path(href));
    }
    let base_path = b.path.split('?').next().unwrap_or("/");
    if href.starts_with('?') {
        return format!("{}{}{}", b.origin(), base_path, href);
    }
    let dir = &base_path[..base_path.rfind('/').map(|i| i + 1).unwrap_or(1)];
    format!("{}{}", b.origin(), normalize_path(&format!("{}{}", dir, href)))
}

/// Collapse `.` and `..` segments of an absolute path (query kept as-is).
fn normalize_path(path: &str) -> String {
    let (p, query) = match path.find('?') {
        Some(i) => (&path[..i], &path[i..]),
        None => (path, ""),
    };
    let mut out: Vec<&str> = Vec::new();
    let trailing = p.ends_with('/') || p.ends_with("/.") || p.ends_with("/..");
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => { out.pop(); }
            s => out.push(s),
        }
    }
    let mut s = String::from("/");
    s.push_str(&out.join("/"));
    if trailing && !s.ends_with('/') {
        s.push('/');
    }
    s.push_str(query);
    s
}

// ── TCP ───────────────────────────────────────────────────────────────────────

/// Blocking TCP stream over the OxideOS socket syscalls.
///
/// The kernel sockets are non-blocking (EAGAIN = -11), so reads and writes
/// sleep-and-retry until data moves or a timeout passes.
pub struct TcpStream {
    fd: i64,
    timeout_ticks: u64,
    /// Time spent waiting since the last `SLOW_BYTES` were complete, and what came since.
    waited: u64,
    got: usize,
}

const EAGAIN: i64 = -11;

impl TcpStream {
    pub fn connect(host: &str, port: u16) -> Result<Self, String> {
        let ip = match parse_ipv4(host) {
            Some(ip) => ip,
            None => dns_resolve(host.as_bytes())
                .ok_or_else(|| format!("DNS lookup failed for {}", host))?,
        };
        let fd = socket(AF_INET, SOCK_STREAM, 0);
        if fd < 0 {
            return Err("Out of sockets".to_string());
        }
        if connect(fd, &SockAddrIn::new(ip, port)) < 0 {
            close_socket(fd);
            return Err(format!("Cannot connect to {}:{}", host, port));
        }
        Ok(Self { fd, timeout_ticks: CONNECT_TIMEOUT_S * TICKS_PER_SEC, waited: 0, got: 0 })
    }
}

impl Drop for TcpStream {
    fn drop(&mut self) {
        close_socket(self.fd);
    }
}

impl ErrorType for TcpStream {
    type Error = ErrorKind;
}

impl Read for TcpStream {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, ErrorKind> {
        if buf.is_empty() {
            return Ok(0);
        }
        let start = get_time();
        loop {
            let n = recv(self.fd, buf);
            if n >= 0 {
                // Once data flows, later stalls get the (longer) idle timeout.
                self.timeout_ticks = IDLE_TIMEOUT_S * TICKS_PER_SEC;
                self.waited += get_time().wrapping_sub(start);
                self.got += n as usize;
                if self.got >= SLOW_BYTES {
                    (self.waited, self.got) = (0, 0);
                } else if n > 0 && self.waited > SLOW_S * TICKS_PER_SEC {
                    return Err(ErrorKind::TimedOut);
                }
                return Ok(n as usize);
            }
            if n != EAGAIN {
                return Err(ErrorKind::ConnectionReset);
            }
            if get_time().wrapping_sub(start) > self.timeout_ticks {
                return Err(ErrorKind::TimedOut);
            }
            sleep_ms(5);
        }
    }
}

impl Write for TcpStream {
    fn write(&mut self, buf: &[u8]) -> Result<usize, ErrorKind> {
        if buf.is_empty() {
            return Ok(0);
        }
        // Before the handshake completes the kernel reports EAGAIN, so this
        // loop is also where "connection timed out" is detected.
        let start = get_time();
        loop {
            let n = send(self.fd, buf);
            if n > 0 {
                return Ok(n as usize);
            }
            if n != EAGAIN && n != 0 {
                return Err(ErrorKind::BrokenPipe);
            }
            if get_time().wrapping_sub(start) > self.timeout_ticks {
                return Err(ErrorKind::TimedOut);
            }
            sleep_ms(5);
        }
    }

    fn flush(&mut self) -> Result<(), ErrorKind> {
        Ok(())
    }
}

fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut parts = s.split('.');
    for o in out.iter_mut() {
        *o = parts.next()?.parse().ok()?;
    }
    if parts.next().is_some() { None } else { Some(out) }
}

/// Why something failed, and if it may work when it is tried again.
struct Failure { why: String, again: bool }

impl From<String> for Failure {
    fn from(why: String) -> Self { Self { why, again: false } }
}

impl From<Failure> for String {
    fn from(f: Failure) -> Self { f.why }
}

fn passing(why: String) -> Failure { Failure { why, again: true } }

fn io_err(kind: ErrorKind, host: &str) -> Failure {
    passing(match kind {
        ErrorKind::TimedOut => format!("Connection to {} timed out", host),
        ErrorKind::ConnectionReset => format!("Connection to {} was reset", host),
        _ => format!("Network error talking to {} ({:?})", host, kind),
    })
}

/// Errors of a server that is busy or being repaired.
fn busy(status: u16) -> bool { status == 408 || status >= 500 }

/// Wait before the next try: 1, 2, 4... seconds.
fn pause(failed: u32) { sleep_ms(1000 << (failed - 1)); }

// ── Randomness for TLS ────────────────────────────────────────────────────────

/// ChaCha20 CSPRNG seeded from the kernel's random bytes, mixed with the jitter of
/// the processor's counter, the tick counter and the PID.
fn tls_rng() -> ChaCha20Rng {
    let mut seed = [0u8; 32];
    oxide_rt::random(&mut seed);
    let mut acc: u64 = 0x9E37_79B9_7F4A_7C15 ^ get_time() ^ ((getpid() as u64) << 32);
    for chunk in seed.chunks_mut(8) {
        // Stir with a few samples around syscalls (timing jitter).
        for _ in 0..4 {
            acc = (acc ^ oxide_rt::counter()).wrapping_mul(0x100_0000_01B3);
            acc ^= get_time();
        }
        for (to, noise) in chunk.iter_mut().zip(acc.to_le_bytes()) { *to ^= noise; }
        acc = acc.rotate_left(29);
    }
    ChaCha20Rng::from_seed(seed)
}

/// Starts the error text of a fetch refused because of the certificate, so
/// the browser can show a security warning instead of a generic error.
pub const CERT_ERROR_PREFIX: &str = "Certificate error: ";

// ── HTTP ──────────────────────────────────────────────────────────────────────

pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
    /// URL after following redirects.
    pub final_url: String,
    /// The page came over TLS with a verified certificate.
    pub secure: bool,
    /// For secure pages: the root CA the certificate chains to, plus a note
    /// if dates could not be checked.
    pub trust_note: String,
    pub content_type: String,
    /// With status 401: how to prove who we are (`WWW-Authenticate`).
    pub authenticate: String,
    /// All of it arrived, as far as the server said how much there is.
    pub complete: bool,
}

/// Fetch `url`, following up to `MAX_REDIRECTS` redirects (including
/// http → https upgrades and relative `Location`s).
pub fn fetch(url: &str) -> Result<Response, String> { fetch_with(url, "") }

/// The same with more header lines, each ended by `\r\n`. They may have secrets,
/// so another server that this one redirects to does not get them.
pub fn fetch_with(url: &str, headers: &str) -> Result<Response, String> { Ok(fetch_once(url, headers)?) }

/// The same for programs that need the whole answer: a connection that stalls or
/// breaks off, or a server that is busy, is tried again.
pub fn fetch_whole(url: &str, headers: &str) -> Result<Response, String> {
    let mut failed = 0;
    loop {
        let result = fetch_once(url, headers);
        failed += 1;
        let again = match &result { Ok(r) => !r.complete || busy(r.status), Err(f) => f.again };
        if !again || failed == TRIES {
            return match result {
                Ok(r) if !r.complete => Err(format!("The answer from {} broke off", r.final_url)),
                other => Ok(other?),
            };
        }
        pause(failed);
    }
}

fn fetch_once(url: &str, headers: &str) -> Result<Response, Failure> {
    let mut current = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let u = parse_url(&current).ok_or_else(|| format!("Invalid URL: {}", current))?;
        let headers = headers_for(&u, url, headers);
        let (raw, trust_note) = if u.https { request_tls(&u, headers)? } else { (request_plain(&u, headers)?, String::new()) };
        let head = parse_head(&raw).ok_or_else(|| "Malformed HTTP response".to_string())?;

        if matches!(head.status, 301 | 302 | 303 | 307 | 308) {
            if let Some(loc) = head.header(&raw, "location") {
                current = resolve_url(loc, &u.to_string());
                continue;
            }
        }

        let body = &raw[head.body_start..];
        let body = if head.header(&raw, "transfer-encoding")
            .map(|v| v.to_ascii_lowercase().contains("chunked"))
            .unwrap_or(false)
        {
            dechunk(body)
        } else if let Some(n) = head.header(&raw, "content-length").and_then(|v| v.trim().parse::<usize>().ok()) {
            body[..n.min(body.len())].to_vec()
        } else {
            body.to_vec()
        };

        if let Some(enc) = head.header(&raw, "content-encoding") {
            let enc = enc.trim().to_ascii_lowercase();
            if enc != "identity" && !enc.is_empty() {
                return Err(format!("Server sent compressed content ({}), which is not supported", enc).into());
            }
        }

        return Ok(Response {
            status: head.status,
            body,
            final_url: u.to_string(),
            secure: u.https,
            trust_note,
            content_type: head.header(&raw, "content-type").unwrap_or("").to_ascii_lowercase(),
            authenticate: head.header(&raw, "www-authenticate").unwrap_or("").to_string(),
            complete: message_complete(&raw) || head.header(&raw, "content-length").or(head.header(&raw, "transfer-encoding")).is_none(),
        });
    }
    Err("Too many redirects".to_string().into())
}

/// `headers`, if `u` is on the server that they are meant for.
fn headers_for<'a>(u: &Url, first: &str, headers: &'a str) -> &'a str {
    match parse_url(first) {
        Some(f) if f.host == u.host && f.port == u.port && f.https == u.https => headers,
        _ => "",
    }
}

fn build_request(u: &Url, headers: &str) -> String {
    let host = if u.default_port() { u.host.clone() } else { format!("{}:{}", u.host, u.port) };
    format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: {}\r\n\
         {}Accept-Encoding: identity\r\nAccept-Language: en\r\nConnection: close\r\n{}\r\n",
        u.path, host, USER_AGENT,
        if headers.contains("Accept:") { "" } else { "Accept: text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.5\r\n" },
        headers
    )
}

/// Reads the next part of a response; 0 is the end.
type Reader<'a> = &'a mut dyn FnMut(&mut [u8]) -> Result<usize, Failure>;

fn request_plain(u: &Url, headers: &str) -> Result<Vec<u8>, Failure> {
    with_plain(u, headers, |read| read_response(read))
}

/// Ask for `u` and let `f` read the response.
fn with_plain<T>(u: &Url, headers: &str, f: impl FnOnce(Reader) -> Result<T, Failure>) -> Result<T, Failure> {
    let mut tcp = TcpStream::connect(&u.host, u.port).map_err(passing)?;
    tcp.write_all(build_request(u, headers).as_bytes()).map_err(|e| io_err(e, &u.host))?;
    f(&mut |buf| tcp.read(buf).map_err(|e| io_err(e, &u.host)))
}

/// Gets the parts of a file as they arrive, with its whole size.
type Sink<'a> = &'a mut dyn FnMut(&[u8], usize) -> Result<(), String>;

/// Fetch a file of any size. If the connection stalls or breaks off, this goes on
/// where it stopped; `sink` gets each part once.
pub fn download(url: &str, sink: Sink) -> Result<(), String> {
    download_with(url, &mut || Ok(String::new()), sink)
}

/// The same with more header lines; see `fetch_with`. They are asked for before
/// each try, because a pass may be too old by then.
pub fn download_with(url: &str, headers: &mut dyn FnMut() -> Result<String, String>, sink: Sink) -> Result<(), String> {
    let mut file = Partial { done: 0, size: None, sink };
    let (mut failed, mut before) = (0, 0);
    loop {
        let Err(f) = download_rest(url, &headers()?, &mut file) else { return Ok(()) };
        // Counts tries that brought next to nothing.
        if file.done - before > 64 * 1024 { failed = 0; }
        before = file.done;
        failed += 1;
        if !f.again || failed == TRIES { return Err(f.why); }
        oxide_rt::println!("\n{}; trying again", f.why);
        pause(failed);
    }
}

/// A file that is being downloaded: `done` bytes are in the sink.
struct Partial<'a> { done: usize, size: Option<usize>, sink: Sink<'a> }

fn download_rest(url: &str, headers: &str, file: &mut Partial) -> Result<(), Failure> {
    let mut current = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let u = parse_url(&current).ok_or_else(|| format!("Invalid URL: {}", current))?;
        let mut headers = headers_for(&u, url, headers).to_string();
        if file.done > 0 { headers.push_str(&format!("Range: bytes={}-\r\n", file.done)); }
        let body = |read: Reader| save_body(read, file, &u);
        let redirect = if u.https { with_tls(&u, &headers, body)?.0 } else { with_plain(&u, &headers, body)? };
        match redirect {
            None => return Ok(()),
            Some(to) if u.https && !resolve_url(&to, &current).starts_with("https://") =>
                return Err(format!("{} sends us on to an insecure address", u.host).into()),
            Some(to) => current = resolve_url(&to, &current),
        }
    }
    Err("Too many redirects".to_string().into())
}

/// Give the body of a response to the file's sink, or return where it redirects to.
fn save_body(read: Reader, file: &mut Partial, u: &Url) -> Result<Option<String>, Failure> {
    let mut chunk = alloc::vec![0u8; 64 * 1024];
    let mut raw: Vec<u8> = Vec::new();
    let head = loop {
        if let Some(head) = parse_head(&raw) { break head; }
        let n = read(&mut chunk)?;
        if n == 0 || raw.len() > 64 * 1024 { return Err(passing(format!("{} sent no proper answer", u.host))); }
        raw.extend_from_slice(&chunk[..n]);
    };
    let length = || head.header(&raw, "content-length").and_then(|v| v.parse::<usize>().ok())
        .ok_or_else(|| format!("{} does not say how large the file is", u.host));
    // Where this answer begins in the file, and how large the file is. A server
    // that can only send all of it answers 200.
    let (mut at, size) = match head.status {
        200 => (0, length()?),
        206 => head.header(&raw, "content-range").and_then(part_of).filter(|&(from, _)| from == file.done)
            .ok_or_else(|| format!("{} sent another part than was asked for", u.host))?,
        301 | 302 | 303 | 307 | 308 => {
            let to = head.header(&raw, "location").ok_or("Redirect without an address".to_string())?;
            return Ok(Some(to.to_string()));
        }
        404 => return Err(format!("{} is not there", u.to_string()).into()),
        s   => return Err(Failure { why: format!("{} answered with error {}", u.host, s), again: busy(s) }),
    };
    if *file.size.get_or_insert(size) != size { return Err(format!("{} changed while it was downloaded", u.to_string()).into()); }
    let mut part = &raw[head.body_start..];
    loop {
        let n = part.len().min(size - at);
        let known = file.done.saturating_sub(at).min(n);
        at += n;
        if n > known || size == 0 {
            (file.sink)(&part[known..n], size)?;
            file.done = at;
        }
        if at == size { return Ok(None); }
        let n = read(&mut chunk)?;
        if n == 0 { return Err(passing(format!("{} closed the connection too early", u.host))); }
        part = &chunk[..n];
    }
}

/// `bytes FROM-TO/SIZE`: where a part begins, and the size of the whole file.
fn part_of(range: &str) -> Option<(usize, usize)> {
    let (part, size) = range.strip_prefix("bytes ")?.split_once('/')?;
    let (from, size) = (part.split_once('-')?.0.parse().ok()?, size.parse().ok()?);
    (from < size).then_some((from, size))
}

/// Fetch over TLS 1.3, refusing servers whose certificate does not verify.
/// Returns the raw response and a note on who vouched for the server.
fn request_tls(u: &Url, headers: &str) -> Result<(Vec<u8>, String), Failure> {
    with_tls(u, headers, |read| read_response(read))
}

/// `with_plain` over TLS.
fn with_tls<T>(u: &Url, headers: &str, f: impl FnOnce(Reader) -> Result<T, Failure>) -> Result<(T, String), Failure> {
    let tcp = TcpStream::connect(&u.host, u.port).map_err(passing)?;
    // A TLS record is at most 16 KiB of plaintext plus overhead.
    let mut read_buf = alloc::vec![0u8; 16640];
    let mut write_buf = alloc::vec![0u8; 4096];
    let config = TlsConfig::new()
        .with_server_name(&u.host)
        .enable_rsa_signatures();
    let mut tls: TlsConnection<'_, TcpStream, Aes128GcmSha256> =
        TlsConnection::new(tcp, &mut read_buf, &mut write_buf);
    let mut provider = crate::certs::VerifyingProvider::<Aes128GcmSha256, _>::new(tls_rng(), oxide_rt::unix_time());
    let opened = tls.open(TlsContext::new(&config, &mut provider));
    if let Some(why) = provider.verifier.error.take() {
        return Err(format!("{}{} is not secure: {}.", CERT_ERROR_PREFIX, u.host, why).into());
    }
    opened.map_err(|e| match e {
        TlsError::Io(kind) => io_err(kind, &u.host),
        TlsError::IoError => passing(format!("{} closed the connection", u.host)),
        e => format!("TLS handshake with {} failed ({:?}). The server may not support TLS 1.3", u.host, e).into(),
    })?;
    // embedded-tls skips verification steps whose messages never arrive, so
    // insist that both happened before sending anything.
    if !provider.authenticated() {
        return Err(format!("{}{} is not secure: the server did not prove its identity.", CERT_ERROR_PREFIX, u.host).into());
    }
    let trust_note = match provider.verifier.verified.as_ref() {
        Some(v) if v.time_checked => format!("verified by {}", v.root),
        Some(v) => format!("verified by {} (clock unset: dates not checked)", v.root),
        None => String::new(),
    };
    tls.write_all(build_request(u, headers).as_bytes())
        .and_then(|_| tls.flush())
        .map_err(|e| passing(format!("TLS write to {} failed ({:?})", u.host, e)))?;
    let host = u.host.clone();
    let mut got_any = false;
    let raw = f(&mut |buf| match tls.read(buf) {
        Ok(n) => { if n > 0 { got_any = true; } Ok(n) }
        Err(TlsError::Io(ErrorKind::TimedOut)) => Err(io_err(ErrorKind::TimedOut, &host)),
        // Many servers just drop the TCP connection instead of sending
        // close_notify; after we have data that is a normal end of body.
        Err(_) if got_any => Ok(0),
        Err(e) => Err(passing(format!("TLS read from {} failed ({:?})", host, e))),
    })?;
    Ok((raw, trust_note))
}

/// Read until EOF, the size cap, or the message is complete per its headers
/// (some servers keep the socket open despite `Connection: close`).
fn read_response(read: Reader) -> Result<Vec<u8>, Failure> {
    let mut raw: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut chunk = alloc::vec![0u8; 16 * 1024];
    loop {
        let n = match read(&mut chunk) {
            Ok(n) => n,
            // Keep what arrived if the peer stalls after sending something.
            Err(_) if !raw.is_empty() => break,
            Err(e) => return Err(e),
        };
        if n == 0 { break; }
        let take = n.min(MAX_RESPONSE - raw.len());
        raw.extend_from_slice(&chunk[..take]);
        if raw.len() >= MAX_RESPONSE || message_complete(&raw) { break; }
    }
    if raw.is_empty() {
        return Err(passing("Server closed the connection without responding".to_string()));
    }
    Ok(raw)
}

fn message_complete(raw: &[u8]) -> bool {
    let Some(head) = parse_head(raw) else { return false };
    let body = &raw[head.body_start..];
    if let Some(te) = head.header(raw, "transfer-encoding") {
        if te.to_ascii_lowercase().contains("chunked") {
            return body.ends_with(b"0\r\n\r\n");
        }
    }
    if let Some(n) = head.header(raw, "content-length").and_then(|v| v.trim().parse::<usize>().ok()) {
        return body.len() >= n;
    }
    // 204/304 have no body.
    matches!(head.status, 204 | 304)
}

struct Head {
    status: u16,
    /// Byte range of the header block (after the status line).
    headers: core::ops::Range<usize>,
    body_start: usize,
}

impl Head {
    /// Value of the first header named `name` (case-insensitive).
    fn header<'a>(&self, raw: &'a [u8], name: &str) -> Option<&'a str> {
        let block = core::str::from_utf8(&raw[self.headers.clone()]).ok()?;
        block.lines().find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.trim().eq_ignore_ascii_case(name) { Some(v.trim()) } else { None }
        })
    }
}

fn parse_head(raw: &[u8]) -> Option<Head> {
    if !raw.starts_with(b"HTTP/") { return None; }
    let end = find(raw, b"\r\n\r\n").map(|i| (i, i + 4))
        .or_else(|| find(raw, b"\n\n").map(|i| (i, i + 2)))?;
    let line_end = raw.iter().position(|&b| b == b'\n')?;
    let status_line = core::str::from_utf8(&raw[..line_end]).ok()?;
    let status = status_line.split_whitespace().nth(1)?.parse().ok()?;
    Some(Head { status, headers: (line_end + 1).min(end.0)..end.0, body_start: end.1 })
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Decode `Transfer-Encoding: chunked`. Tolerates a truncated final chunk.
fn dechunk(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    loop {
        let Some(nl) = data.iter().position(|&b| b == b'\n') else { break };
        let size_str = core::str::from_utf8(&data[..nl]).unwrap_or("").trim();
        let size_str = size_str.split(';').next().unwrap_or("");
        let Ok(size) = usize::from_str_radix(size_str, 16) else { break };
        data = &data[nl + 1..];
        if size == 0 { break; }
        let take = size.min(data.len());
        out.extend_from_slice(&data[..take]);
        data = &data[take..];
        // Skip the CRLF after the chunk data.
        if data.starts_with(b"\r\n") { data = &data[2..]; } else if data.starts_with(b"\n") { data = &data[1..]; }
    }
    out
}
