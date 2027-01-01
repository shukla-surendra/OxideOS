//! Getting images from registries: the "distribution" protocol of the OCI,
//! which Docker Hub and the others speak. Everything is asked for without an
//! account, except from registries that `oci login` was used for.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use oxide_archive::files::{self, CREATE, File};
use oxide_net::Response;
use oxide_rt::{self as rt, print, println};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// This kind of computer, as images call it.
const ARCH: &str = if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" };

const ACCEPT: &str = "Accept: application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, \
application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.docker.distribution.manifest.v2+json\r\n";

/// Where an image is: `nginx`, `nginx:alpine`, `ghcr.io/owner/name:1.0`,
/// `name@sha256:...`. With `http://` in front the registry is asked without
/// encryption, for one in the own network.
pub struct Reference { pub registry: String, pub repository: String, pub version: String, plain: bool }

impl Reference {
    pub fn parse(text: &str) -> Result<Self, String> {
        let (plain, rest) = match text.strip_prefix("http://") { Some(r) => (true, r), None => (false, text) };
        let (rest, digest) = match rest.split_once('@') { Some((r, d)) => (r, Some(d)), None => (rest, None) };
        let (registry, path) = match rest.split_once('/') {
            Some((host, path)) if plain || host.contains(['.', ':']) || host == "localhost" => (host, path),
            _ => ("docker.io", rest),
        };
        let (path, tag) = match path.rsplit_once(':') { Some((p, t)) => (p, t), None => (path, "latest") };
        let ok = |s: &str, more: &str| !s.is_empty() && !s.contains("..") && s.bytes().all(|b| b.is_ascii_alphanumeric() || more.as_bytes().contains(&b));
        if !ok(registry, ".-:") || !ok(path, "._-/") || !ok(tag, "._-") || digest.is_some_and(|d| hex_of(d).is_none()) {
            return Err(format!("{text} is not the name of an image"));
        }
        let repository = if registry == "docker.io" && !path.contains('/') { format!("library/{path}") } else { path.to_string() };
        Ok(Self { registry: registry.to_string(), repository, version: digest.unwrap_or(tag).to_string(), plain })
    }

    /// The whole name, by which the image is kept.
    pub fn name(&self) -> String {
        let sign = if self.version.starts_with("sha256:") { '@' } else { ':' };
        format!("{}/{}{sign}{}", self.registry, self.repository, self.version)
    }

    /// The name as people write it.
    pub fn short(&self) -> String {
        let name = self.name();
        name.strip_prefix("docker.io/library/").or(name.strip_prefix("docker.io/")).unwrap_or(&name).to_string()
    }

    fn url(&self, what: &str, which: &str) -> String {
        let host = if self.registry == "docker.io" { "registry-1.docker.io" } else { &self.registry };
        format!("{}://{host}/v2/{}/{what}/{which}", if self.plain { "http" } else { "https" }, self.repository)
    }
}

const LOGINS: &str = "/var/lib/oci/logins";

/// The header line with the account for a registry, if there is one.
fn account(registry: &str) -> Option<String> {
    files::read_text(&format!("{LOGINS}/{registry}")).ok().filter(|a| !a.is_empty()).map(|a| format!("Authorization: Basic {}\r\n", a.trim()))
}

/// The name of a registry as `oci login` gets it, and whether to ask it without encryption.
fn registry_name(text: &str) -> Result<(&str, bool), String> {
    let (plain, rest) = match text.strip_prefix("http://") { Some(r) => (true, r), None => (false, text.strip_prefix("https://").unwrap_or(text)) };
    let name = rest.trim_end_matches('/');
    let ok = !name.is_empty() && !name.contains("..") && name.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b));
    if ok { Ok((name, plain)) } else { Err(format!("{text} is not the name of a registry")) }
}

/// Keep an account for a registry, if that accepts it.
pub fn login(registry: &str, user: &str, password: &str) -> Result<(), String> {
    let (name, plain) = registry_name(registry)?;
    let host = if name == "docker.io" { "registry-1.docker.io" } else { name };
    let url = format!("{}://{host}/v2/", if plain { "http" } else { "https" });
    let account = base64(format!("{user}:{password}").as_bytes());
    let header = format!("Authorization: Basic {account}\r\n");
    let answer = oxide_net::fetch_whole(&url, "")?;
    let wrong = || format!("{name} does not accept this name and password");
    match answer.status {
        200 => return Err(format!("{name} lets everybody in; there is no need for an account")),
        401 if is_basic(&answer.authenticate) => if oxide_net::fetch_whole(&url, &header)?.status != 200 { return Err(wrong()) },
        401 => { token(&answer.authenticate, "", &header, plain)?.ok_or_else(wrong)?; }
        s => return Err(format!("{name} answered with error {s}")),
    }
    files::make_dirs(LOGINS)?;
    let path = format!("{LOGINS}/{name}");
    files::replace(&path, &account)?;
    rt::chmod(&path, 0o600);
    Ok(())
}

pub fn logout(registry: &str) -> Result<(), String> {
    let (name, _) = registry_name(registry)?;
    if rt::unlink(&format!("{LOGINS}/{name}")) < 0 { return Err(format!("there is no account for {name}")); }
    Ok(())
}

fn is_basic(wanted: &str) -> bool { wanted.to_ascii_lowercase().starts_with("basic") }

/// Get a pass from where the registry sends us, with `header` or without an account.
/// `None` if we don't get one.
fn token(wanted: &str, scope: &str, header: &str, plain: bool) -> Result<Option<String>, String> {
    let Some(realm) = quoted(wanted, "realm").filter(|r| wanted.to_ascii_lowercase().starts_with("bearer") && (plain || r.starts_with("https://"))) else { return Ok(None) };
    let sign = if realm.contains('?') { '&' } else { '?' };
    let answer = oxide_net::fetch_whole(&format!("{realm}{sign}service={}{scope}", quoted(wanted, "service").unwrap_or("")), header)?;
    if answer.status != 200 { return Ok(None); }
    let json = parse(&answer.body)?;
    Ok(json["token"].as_str().or(json["access_token"].as_str()).filter(|t| !t.contains(['\r', '\n'])).map(Into::into))
}

fn base64(data: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 { out.push(if i <= c.len() { DIGITS[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' }); }
    }
    out
}

/// The digits of `sha256:<digits>`.
pub fn hex_of(digest: &str) -> Option<&str> {
    digest.strip_prefix("sha256:").filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
}

fn hex(bytes: &[u8]) -> String { bytes.iter().map(|b| format!("{b:02x}")).collect() }

pub struct Registry<'a> {
    image: &'a Reference,
    /// The header line that lets us in, and when we got it.
    pass: String,
    since: u64,
}

pub struct Layer { pub digest: String, pub size: u64 }
pub struct Manifest { pub digest: String, pub config: String, pub layers: Vec<Layer> }

/// The value of `key="..."` in a header.
fn quoted<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let at = text.find(&format!("{key}=\""))? + key.len() + 2;
    text[at..].split('"').next()
}

fn now() -> u64 { rt::unix_time().unwrap_or(0) }

impl<'a> Registry<'a> {
    pub fn new(image: &'a Reference) -> Self { Self { image, pass: String::new(), since: 0 } }

    /// Get a pass as the registry says in its answer to a request without one.
    fn sign_in(&mut self, wanted: &str) -> Result<(), String> {
        let refused = || format!("{} does not let us have {}: it is private, or there is no such image. If it is private: oci login", self.image.registry, self.image.short());
        let account = account(&self.image.registry);
        // Amazon's ECR takes the account itself; others give a pass for it.
        self.pass = if is_basic(wanted) { account.ok_or_else(refused)? } else {
            let scope = format!("&scope=repository:{}:pull", self.image.repository);
            let token = token(wanted, &scope, account.as_deref().unwrap_or(""), self.image.plain)?.ok_or_else(refused)?;
            format!("Authorization: Bearer {token}\r\n")
        };
        self.since = now();
        Ok(())
    }

    fn ask(&mut self, what: &str, which: &str) -> Result<Response, String> {
        let url = self.image.url(what, which);
        let mut answer = oxide_net::fetch_whole(&url, &format!("{ACCEPT}{}", self.pass))?;
        if answer.status == 401 {
            self.sign_in(&answer.authenticate)?;
            answer = oxide_net::fetch_whole(&url, &format!("{ACCEPT}{}", self.pass))?;
        }
        match answer.status {
            200 => Ok(answer),
            401 | 403 | 404 => Err(format!("{} has no image {}, or it is not for us; if it is private: oci login", self.image.registry, self.image.short())),
            429 => Err(format!("{} says that this address got too many images lately; try again later", self.image.registry)),
            s => Err(format!("{} answered with error {s}", self.image.registry)),
        }
    }

    /// Get a small document, and check it if it is asked for by its hash.
    fn document(&mut self, what: &str, which: &str) -> Result<(Vec<u8>, String), String> {
        let body = self.ask(what, which)?.body;
        let digest = format!("sha256:{}", hex(&Sha256::digest(&body)));
        if which.starts_with("sha256:") && which != digest { return Err(format!("{} sent something else than was asked for", self.image.registry)); }
        Ok((body, digest))
    }

    /// What the image is made of, for this kind of computer.
    pub fn manifest(&mut self) -> Result<Manifest, String> {
        let (body, mut digest) = self.document("manifests", &self.image.version)?;
        let mut json = parse(&body)?;
        if let Some(list) = json["manifests"].as_array() {
            let ours = list.iter().find(|m| m["platform"]["os"] == "linux" && m["platform"]["architecture"] == ARCH)
                .ok_or_else(|| format!("{} is not made for {ARCH}", self.image.short()))?;
            let which = digest_in(ours)?;
            let (body, found) = self.document("manifests", &which)?;
            (json, digest) = (parse(&body)?, found);
        }
        let layers = json["layers"].as_array().ok_or_else(|| format!("{} is no image that can be run", self.image.short()))?;
        let layers = layers.iter().map(|l| {
            let kind = l["mediaType"].as_str().unwrap_or("");
            if !kind.ends_with("gzip") { return Err(format!("a part of {} is packed in a way that is not known here: {kind}", self.image.short())); }
            Ok(Layer { digest: digest_in(l)?, size: l["size"].as_u64().unwrap_or(0) })
        }).collect::<Result<_, _>>()?;
        Ok(Manifest { digest, config: digest_in(&json["config"])?, layers })
    }

    pub fn config(&mut self, manifest: &Manifest) -> Result<String, String> {
        let (body, _) = self.document("blobs", &manifest.config)?;
        String::from_utf8(body).map_err(|_| "the image's settings are not text".to_string())
    }

    /// Get a layer into the file `path`, and check its hash.
    pub fn layer(&mut self, layer: &Layer, path: &str) -> Result<(), String> {
        let url = self.image.url("blobs", &layer.digest);
        let mut file = File::open(path, CREATE)?;
        let mut hash = Sha256::new();
        let (mut done, mut shown) = (0u64, 0);
        // The network gives small pieces; the disk is fastest with large ones.
        let mut waiting: Vec<u8> = Vec::with_capacity(512 * 1024);
        let mut pass = || {
            // Passes are good for five minutes.
            if !self.pass.is_empty() && now().saturating_sub(self.since) > 200 {
                self.pass.clear();
                self.ask("manifests", &self.image.version)?;
            }
            Ok(self.pass.clone())
        };
        oxide_net::download_with(&url, &mut pass, &mut |part, total| {
            hash.update(part);
            waiting.extend_from_slice(part);
            done += part.len() as u64;
            if waiting.len() >= 384 * 1024 || done == total as u64 {
                file.write(&waiting)?;
                waiting.clear();
            }
            let tenths = done * 10 / total.max(1) as u64;
            if total > 3_000_000 && tenths > shown { print!(" {}%", tenths * 10); shown = tenths; }
            Ok(())
        })?;
        if shown > 0 { println!(); }
        if format!("sha256:{}", hex(&hash.finalize())) != layer.digest { return Err("a part of the image arrived damaged".to_string()); }
        Ok(())
    }
}

fn digest_in(json: &Value) -> Result<String, String> {
    json["digest"].as_str().filter(|d| hex_of(d).is_some()).map(Into::into).ok_or_else(|| "the image's description is damaged".to_string())
}

pub fn parse(text: &[u8]) -> Result<Value, String> {
    serde_json::from_slice(text).map_err(|_| "the answer of the registry makes no sense".to_string())
}
