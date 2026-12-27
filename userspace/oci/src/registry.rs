//! Getting images from registries: the "distribution" protocol of the OCI,
//! which Docker Hub and the others speak. Everything is asked for without an
//! account, so only public images can be had.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use oxide_archive::files::{CREATE, File};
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
        let refused = || format!("{} does not let us have {}: it is private, or there is no such image", self.image.registry, self.image.short());
        let realm = quoted(wanted, "realm").filter(|_| wanted.to_ascii_lowercase().starts_with("bearer")).ok_or_else(refused)?;
        if !self.image.plain && !realm.starts_with("https://") { return Err(refused()); }
        let url = format!("{realm}?service={}&scope=repository:{}:pull", quoted(wanted, "service").unwrap_or(""), self.image.repository);
        let answer = oxide_net::fetch(&url)?;
        if answer.status != 200 { return Err(refused()); }
        let json = parse(&answer.body)?;
        let token = json["token"].as_str().or(json["access_token"].as_str()).ok_or_else(refused)?;
        if token.contains(['\r', '\n']) { return Err(refused()); }
        self.pass = format!("Authorization: Bearer {token}\r\n");
        self.since = now();
        Ok(())
    }

    fn ask(&mut self, what: &str, which: &str) -> Result<Response, String> {
        let url = self.image.url(what, which);
        let mut answer = oxide_net::fetch_with(&url, &format!("{ACCEPT}{}", self.pass))?;
        if answer.status == 401 {
            self.sign_in(&answer.authenticate)?;
            answer = oxide_net::fetch_with(&url, &format!("{ACCEPT}{}", self.pass))?;
        }
        match answer.status {
            200 => Ok(answer),
            401 | 403 | 404 => Err(format!("{} has no public image {}", self.image.registry, self.image.short())),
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
        // Passes are good for five minutes.
        if !self.pass.is_empty() && now().saturating_sub(self.since) > 200 {
            self.pass.clear();
            self.ask("manifests", &self.image.version)?;
        }
        let mut file = File::open(path, CREATE)?;
        let mut hash = Sha256::new();
        let (mut done, mut shown) = (0u64, 0);
        // The network gives small pieces; the disk is fastest with large ones.
        let mut waiting: Vec<u8> = Vec::with_capacity(512 * 1024);
        oxide_net::download_with(&self.image.url("blobs", &layer.digest), &self.pass, &mut |part, total| {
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
