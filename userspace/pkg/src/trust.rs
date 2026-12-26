//! Why a package can be trusted: the repository's index is signed with a key in
//! `/etc/apk/keys`; the index has the hash of each package's control part; and
//! that has the hash of the data.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use rsa::pkcs8::DecodePublicKey;
use rsa::{Pkcs1v15Sign, RsaPublicKey};
use sha1::Sha1;
use sha2::Sha256;

use crate::archive::{Tar, Unpack, hash};
use crate::files;

const KEYS: &str = "/etc/apk/keys";

/// Where missing keys come from, over a connection with a verified certificate.
const KEY_SERVER: &str = "https://alpinelinux.org/keys/";

pub fn base64(data: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 { out.push(if i <= c.len() { DIGITS[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' }); }
    }
    out
}

fn from_base64(text: &str) -> Option<Vec<u8>> {
    let (mut out, mut bits, mut n) = (Vec::new(), 0u32, 0);
    for b in text.bytes().filter(|b| !b.is_ascii_whitespace() && *b != b'=') {
        let v = match b { b'A'..=b'Z' => b - b'A', b'a'..=b'z' => b - b'a' + 26, b'0'..=b'9' => b - b'0' + 52, b'+' => 62, b'/' => 63, _ => return None };
        bits = bits << 6 | v as u32;
        n += 6;
        if n >= 8 { n -= 8; out.push((bits >> n) as u8); }
    }
    Some(out)
}

pub fn hex(data: &[u8]) -> String { data.iter().map(|b| format!("{b:02x}")).collect() }

fn parse_key(pem: &str) -> Option<RsaPublicKey> {
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    RsaPublicKey::from_public_key_der(&from_base64(&body)?).ok()
}

fn key(name: &str) -> Result<RsaPublicKey, String> {
    // It becomes part of a path and of an address.
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"@._-+".contains(&b);
    if !name.bytes().all(plain) || !name.ends_with(".rsa.pub") || name.starts_with('.') {
        return Err("the signature names no proper key".to_string());
    }
    let path = format!("{KEYS}/{name}");
    if files::exists(&path) {
        return parse_key(&files::read_text(&path)?).ok_or_else(|| format!("{path} is not a public key"));
    }
    oxide_rt::println!("Getting the key {name} from alpinelinux.org");
    let mut pem = Vec::new();
    oxide_net::download(&format!("{KEY_SERVER}{name}"), &mut |part, size| {
        if size > 64 * 1024 { return Err("that is not a key".to_string()); }
        pem.extend_from_slice(part);
        Ok(())
    }).map_err(|e| format!("cannot get the key {name}: {e}"))?;
    let pem = String::from_utf8(pem).unwrap_or_default();
    let key = parse_key(&pem).ok_or_else(|| format!("alpinelinux.org has no proper key {name}"))?;
    files::make_dirs(KEYS)?;
    files::replace(&path, &pem)?;
    Ok(key)
}

/// Check the signature of an index, and return where its contents start.
pub fn check_index(path: &str, size: u64) -> Result<u64, String> {
    let mut signatures = Vec::new();
    let mut tar = Tar::new(Unpack::new(path, 0, false)?);
    while let Some(entry) = tar.next()? {
        if entry.path.starts_with(".SIGN.") && entry.size <= 4096 { signatures.push((entry.path, tar.contents()?)); }
    }
    let start = Unpack::new(path, 0, false)?.skip()?;
    let mut problem = "it is not signed".to_string();
    for (name, signature) in signatures {
        let (hashed, scheme, name) = if let Some(name) = name.strip_prefix(".SIGN.RSA256.") {
            (hash::<Sha256>(path, start, size)?, Pkcs1v15Sign::new::<Sha256>(), name)
        } else if let Some(name) = name.strip_prefix(".SIGN.RSA.") {
            (hash::<Sha1>(path, start, size)?, Pkcs1v15Sign::new::<Sha1>(), name)
        } else {
            continue;
        };
        match key(name) {
            Ok(key) if key.verify(scheme, &hashed, &signature).is_ok() => return Ok(start),
            Ok(_) => problem = format!("its signature by {name} is wrong"),
            Err(e) => problem = e,
        }
    }
    Err(problem)
}

/// Check a package against its checksum in the index. Returns its description
/// file, the names of its scripts, and where its data starts.
pub fn check_package(path: &str, size: u64, checksum: &str) -> Result<(String, Vec<String>, u64), String> {
    let control = Unpack::new(path, 0, false)?.skip()?;
    let data = Unpack::new(path, control, false)?.skip()?;
    if checksum != format!("Q1{}", base64(&hash::<Sha1>(path, control, data)?)) {
        return Err("it is not the package that the repository's index describes".to_string());
    }
    let (mut info, mut scripts) = (String::new(), Vec::new());
    let mut tar = Tar::new(Unpack::new(path, control, false)?);
    while let Some(entry) = tar.next()? {
        if entry.path == ".PKGINFO" {
            info = String::from_utf8(tar.contents()?).unwrap_or_default();
        } else if entry.path.starts_with('.') {
            scripts.push(entry.path);
        }
    }
    let expected = info.lines().find_map(|l| l.strip_prefix("datahash = ")).ok_or("it has no data hash")?;
    if expected.trim() != hex(&hash::<Sha256>(path, data, size)?) {
        return Err("its contents are damaged".to_string());
    }
    Ok((info, scripts, data))
}
