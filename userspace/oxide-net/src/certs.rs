//! Server certificate verification for TLS 1.3.
//!
//! The checks follow what browsers (via webpki) do, minus revocation and
//! certificate-policy processing:
//!
//! * the chain is built from the server's certificate up to one of the
//!   trusted roots (`certs/ca-roots.der`), using the intermediates the
//!   server sent, in any order;
//! * every signature on the way up is checked (RSA PKCS#1 v1.5, ECDSA P-256
//!   and P-384, with SHA-256/384/512);
//! * every certificate except the root must be within its validity period;
//! * issuers must be CAs (basicConstraints), allowed to sign certificates
//!   (keyUsage), within their path length, and allowed server auth (EKU);
//! * DNS name constraints on issuers are applied to the server's names;
//! * the host name must match a subjectAltName (the common name is ignored,
//!   as in all current browsers);
//! * the server's CertificateVerify signature must verify with the leaf key,
//!   which proves it holds the private key for this handshake.

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use der::asn1::ObjectIdentifier as Oid;
use der::Decode;
use embedded_tls::blocking::{
    CertificateEntryRef, CertificateRef, CertificateVerifyRef, CryptoProvider, TlsCipherSuite,
    TlsError, TlsVerifier,
};
use embedded_tls::{CryptoRngCore, SignatureScheme};
use sha2::Digest;
use x509_cert::ext::pkix::name::GeneralName;
use x509_cert::ext::pkix::{
    BasicConstraints, ExtendedKeyUsage, KeyUsage, NameConstraints, SubjectAltName,
};

/// The trusted roots for TLS servers, DER certificates back to back. The build
/// makes the file from the build machine's list with `certs/update-roots.py`.
static ROOTS: &[u8] = include_bytes!("../certs/ca-roots.der");

/// Most intermediates allowed between the server certificate and the root.
const MAX_INTERMEDIATES: usize = 6;

const OID_RSA: Oid = Oid::new_unwrap("1.2.840.113549.1.1.1");
const OID_EC: Oid = Oid::new_unwrap("1.2.840.10045.2.1");
const OID_P256: Oid = Oid::new_unwrap("1.2.840.10045.3.1.7");
const OID_P384: Oid = Oid::new_unwrap("1.3.132.0.34");
const OID_RSA_SHA256: Oid = Oid::new_unwrap("1.2.840.113549.1.1.11");
const OID_RSA_SHA384: Oid = Oid::new_unwrap("1.2.840.113549.1.1.12");
const OID_RSA_SHA512: Oid = Oid::new_unwrap("1.2.840.113549.1.1.13");
const OID_ECDSA_SHA256: Oid = Oid::new_unwrap("1.2.840.10045.4.3.2");
const OID_ECDSA_SHA384: Oid = Oid::new_unwrap("1.2.840.10045.4.3.3");
const OID_ECDSA_SHA512: Oid = Oid::new_unwrap("1.2.840.10045.4.3.4");
const OID_BASIC_CONSTRAINTS: Oid = Oid::new_unwrap("2.5.29.19");
const OID_KEY_USAGE: Oid = Oid::new_unwrap("2.5.29.15");
const OID_EXT_KEY_USAGE: Oid = Oid::new_unwrap("2.5.29.37");
const OID_SUBJECT_ALT_NAME: Oid = Oid::new_unwrap("2.5.29.17");
const OID_NAME_CONSTRAINTS: Oid = Oid::new_unwrap("2.5.29.30");
const OID_CERT_POLICIES: Oid = Oid::new_unwrap("2.5.29.32");
const OID_POLICY_CONSTRAINTS: Oid = Oid::new_unwrap("2.5.29.36");
const OID_INHIBIT_ANY_POLICY: Oid = Oid::new_unwrap("2.5.29.54");
const OID_KP_SERVER_AUTH: Oid = Oid::new_unwrap("1.3.6.1.5.5.7.3.1");

// ── Raw DER walking ──────────────────────────────────────────────────────────
//
// Issuer/subject matching compares the names' encoded bytes exactly, as
// webpki does, and signatures cover the exact to-be-signed bytes, so those
// are sliced out of the original encoding rather than re-encoded.

/// Split one DER TLV off `b`: (tag, contents, whole TLV, rest).
fn tlv(b: &[u8]) -> Option<(u8, &[u8], &[u8], &[u8])> {
    let tag = *b.first()?;
    let first = *b.get(1)? as usize;
    let (len, hdr): (usize, usize) = match first {
        n if n < 0x80 => (n, 2),
        0x81 => (*b.get(2)? as usize, 3),
        0x82 => (((*b.get(2)? as usize) << 8) | *b.get(3)? as usize, 4),
        0x83 => (((*b.get(2)? as usize) << 16) | ((*b.get(3)? as usize) << 8) | *b.get(4)? as usize, 5),
        _ => return None,
    };
    let end = hdr.checked_add(len)?;
    if end > b.len() { return None; }
    Some((tag, &b[hdr..end], &b[..end], &b[end..]))
}

/// The parts of a certificate that are compared or hashed byte for byte.
struct Raw<'a> {
    tbs: &'a [u8],
    issuer: &'a [u8],
    subject: &'a [u8],
    spki: &'a [u8],
}

fn raw_parts(cert: &[u8]) -> Option<Raw<'_>> {
    let (0x30, outer, _, _) = tlv(cert)? else { return None };
    let (0x30, tbs_body, tbs, _) = tlv(outer)? else { return None };
    let mut rest = tbs_body;
    if rest.first() == Some(&0xA0) { rest = tlv(rest)?.3; } // [0] version
    rest = tlv(rest)?.3; // serialNumber
    rest = tlv(rest)?.3; // signature AlgorithmIdentifier
    let (_, _, issuer, r) = tlv(rest)?;
    let (_, _, _, r) = tlv(r)?; // validity
    let (_, _, subject, r) = tlv(r)?;
    let (_, _, spki, _) = tlv(r)?;
    Some(Raw { tbs, issuer, subject, spki })
}

/// Iterate over the certificates in a back-to-back DER blob.
fn der_certs(mut b: &[u8]) -> impl Iterator<Item = &[u8]> {
    core::iter::from_fn(move || {
        let (_, _, whole, rest) = tlv(b)?;
        b = rest;
        Some(whole)
    })
}

/// The commonName (or, failing that, organizationName) of an encoded Name,
/// for messages only.
fn display_name(name: &[u8]) -> String {
    for oid in [&[0x55, 0x04, 0x03][..], &[0x55, 0x04, 0x0A][..]] {
        let mut pat = Vec::from(&[0x06u8, 0x03][..]);
        pat.extend_from_slice(oid);
        if let Some(pos) = name.windows(5).position(|w| w == &pat[..]) {
            if let Some((_, val, _, _)) = tlv(&name[pos + 5..]) {
                return String::from_utf8_lossy(val).into_owned();
            }
        }
    }
    "an unnamed authority".to_string()
}

// ── Keys and signatures ──────────────────────────────────────────────────────

enum Key {
    Rsa(rsa::RsaPublicKey),
    P256(p256::ecdsa::VerifyingKey),
    P384(p384::ecdsa::VerifyingKey),
}

fn parse_key(spki_der: &[u8]) -> Result<Key, String> {
    use rsa::pkcs1::DecodeRsaPublicKey;
    let spki = spki::SubjectPublicKeyInfoRef::from_der(spki_der)
        .map_err(|_| "unreadable public key".to_string())?;
    let bits = spki.subject_public_key.raw_bytes();
    if spki.algorithm.oid == OID_RSA {
        let k = rsa::RsaPublicKey::from_pkcs1_der(bits)
            .map_err(|_| "unsupported RSA key".to_string())?;
        return Ok(Key::Rsa(k));
    }
    if spki.algorithm.oid == OID_EC {
        let curve = spki.algorithm.parameters_oid().map_err(|_| "EC key without a curve".to_string())?;
        if curve == OID_P256 {
            return p256::ecdsa::VerifyingKey::from_sec1_bytes(bits)
                .map(Key::P256).map_err(|_| "bad P-256 key".to_string());
        }
        if curve == OID_P384 {
            return p384::ecdsa::VerifyingKey::from_sec1_bytes(bits)
                .map(Key::P384).map_err(|_| "bad P-384 key".to_string());
        }
        return Err(format!("unsupported elliptic curve {}", curve));
    }
    Err(format!("unsupported key type {}", spki.algorithm.oid))
}

#[derive(Clone, Copy)]
enum Hash { S256, S384, S512 }

#[derive(Clone, Copy)]
enum Alg { RsaPkcs1(Hash), RsaPss(Hash), Ecdsa(Hash) }

fn digest(h: Hash, msg: &[u8]) -> Vec<u8> {
    match h {
        Hash::S256 => sha2::Sha256::digest(msg).to_vec(),
        Hash::S384 => sha2::Sha384::digest(msg).to_vec(),
        Hash::S512 => sha2::Sha512::digest(msg).to_vec(),
    }
}

/// Check `sig` over `msg`. ECDSA signatures are DER-encoded, as in both
/// certificates and TLS.
fn verify(key: &Key, alg: Alg, msg: &[u8], sig: &[u8]) -> bool {
    use signature::hazmat::PrehashVerifier;
    match (key, alg) {
        (Key::Rsa(k), Alg::RsaPkcs1(h)) => {
            let d = digest(h, msg);
            match h {
                Hash::S256 => k.verify(rsa::Pkcs1v15Sign::new::<sha2::Sha256>(), &d, sig),
                Hash::S384 => k.verify(rsa::Pkcs1v15Sign::new::<sha2::Sha384>(), &d, sig),
                Hash::S512 => k.verify(rsa::Pkcs1v15Sign::new::<sha2::Sha512>(), &d, sig),
            }.is_ok()
        }
        (Key::Rsa(k), Alg::RsaPss(h)) => {
            let d = digest(h, msg);
            match h {
                Hash::S256 => k.verify(rsa::Pss::new::<sha2::Sha256>(), &d, sig),
                Hash::S384 => k.verify(rsa::Pss::new::<sha2::Sha384>(), &d, sig),
                Hash::S512 => k.verify(rsa::Pss::new::<sha2::Sha512>(), &d, sig),
            }.is_ok()
        }
        (Key::P256(k), Alg::Ecdsa(h)) => p256::ecdsa::Signature::from_der(sig)
            .map(|s| k.verify_prehash(&digest(h, msg), &s).is_ok())
            .unwrap_or(false),
        (Key::P384(k), Alg::Ecdsa(h)) => p384::ecdsa::Signature::from_der(sig)
            .map(|s| k.verify_prehash(&digest(h, msg), &s).is_ok())
            .unwrap_or(false),
        _ => false,
    }
}

fn cert_sig_alg(oid: &Oid) -> Option<Alg> {
    Some(match *oid {
        o if o == OID_RSA_SHA256 => Alg::RsaPkcs1(Hash::S256),
        o if o == OID_RSA_SHA384 => Alg::RsaPkcs1(Hash::S384),
        o if o == OID_RSA_SHA512 => Alg::RsaPkcs1(Hash::S512),
        o if o == OID_ECDSA_SHA256 => Alg::Ecdsa(Hash::S256),
        o if o == OID_ECDSA_SHA384 => Alg::Ecdsa(Hash::S384),
        o if o == OID_ECDSA_SHA512 => Alg::Ecdsa(Hash::S512),
        _ => return None,
    })
}

// ── Parsed certificate ───────────────────────────────────────────────────────

struct Cert<'a> {
    raw: Raw<'a>,
    sig_alg: Oid,
    sig: Vec<u8>,
    not_before: u64,
    not_after: u64,
    /// basicConstraints: (cA, pathLenConstraint), if present.
    basic: Option<(bool, Option<u8>)>,
    /// keyUsage allows keyCertSign; `None` if keyUsage is absent.
    key_cert_sign: Option<bool>,
    /// EKU allows serverAuth; `None` if EKU is absent.
    server_auth: Option<bool>,
    dns_names: Vec<String>,
    ip_addrs: Vec<Vec<u8>>,
    permitted_dns: Vec<String>,
    excluded_dns: Vec<String>,
}

impl<'a> Cert<'a> {
    fn parse(der: &'a [u8]) -> Result<Self, String> {
        let raw = raw_parts(der).ok_or("malformed certificate")?;
        let c = x509_cert::Certificate::from_der(der)
            .map_err(|e| format!("unreadable certificate ({})", e))?;
        let tbs = &c.tbs_certificate;
        if tbs.signature.oid != c.signature_algorithm.oid {
            return Err("certificate signature algorithms disagree".to_string());
        }
        let mut out = Cert {
            raw,
            sig_alg: c.signature_algorithm.oid,
            sig: c.signature.raw_bytes().to_vec(),
            not_before: tbs.validity.not_before.to_unix_duration().as_secs(),
            not_after: tbs.validity.not_after.to_unix_duration().as_secs(),
            basic: None,
            key_cert_sign: None,
            server_auth: None,
            dns_names: Vec::new(),
            ip_addrs: Vec::new(),
            permitted_dns: Vec::new(),
            excluded_dns: Vec::new(),
        };
        let bad = |what: &str| format!("unreadable {} extension", what);
        for ext in tbs.extensions.iter().flatten() {
            let v = ext.extn_value.as_bytes();
            match ext.extn_id {
                id if id == OID_BASIC_CONSTRAINTS => {
                    let bc = BasicConstraints::from_der(v).map_err(|_| bad("basicConstraints"))?;
                    out.basic = Some((bc.ca, bc.path_len_constraint));
                }
                id if id == OID_KEY_USAGE => {
                    let ku = KeyUsage::from_der(v).map_err(|_| bad("keyUsage"))?;
                    out.key_cert_sign = Some(ku.key_cert_sign());
                }
                id if id == OID_EXT_KEY_USAGE => {
                    let eku = ExtendedKeyUsage::from_der(v).map_err(|_| bad("extKeyUsage"))?;
                    out.server_auth = Some(eku.0.iter().any(|o| *o == OID_KP_SERVER_AUTH));
                }
                id if id == OID_SUBJECT_ALT_NAME => {
                    let san = SubjectAltName::from_der(v).map_err(|_| bad("subjectAltName"))?;
                    for n in san.0 {
                        match n {
                            GeneralName::DnsName(d) => out.dns_names.push(d.as_str().to_ascii_lowercase()),
                            GeneralName::IpAddress(ip) => out.ip_addrs.push(ip.as_bytes().to_vec()),
                            _ => {}
                        }
                    }
                }
                id if id == OID_NAME_CONSTRAINTS => {
                    let nc = NameConstraints::from_der(v).map_err(|_| bad("nameConstraints"))?;
                    let dns = |t: Option<Vec<x509_cert::ext::pkix::constraints::name::GeneralSubtree>>| {
                        t.into_iter().flatten().filter_map(|s| match s.base {
                            GeneralName::DnsName(d) => Some(d.as_str().to_ascii_lowercase()),
                            _ => None,
                        }).collect::<Vec<_>>()
                    };
                    out.permitted_dns = dns(nc.permitted_subtrees);
                    out.excluded_dns = dns(nc.excluded_subtrees);
                }
                // Policies are not processed (nor by webpki); ignore them even
                // when marked critical.
                id if id == OID_CERT_POLICIES || id == OID_POLICY_CONSTRAINTS
                    || id == OID_INHIBIT_ANY_POLICY => {}
                id if ext.critical => {
                    return Err(format!("certificate has an unsupported critical extension ({})", id));
                }
                _ => {}
            }
        }
        Ok(out)
    }

    fn subject_name(&self) -> String { display_name(self.raw.subject) }
    fn issuer_name(&self) -> String { display_name(self.raw.issuer) }

    /// Check this certificate's signature with the issuer's public key.
    fn signed_by(&self, issuer_spki: &[u8]) -> Result<(), String> {
        let alg = cert_sig_alg(&self.sig_alg)
            .ok_or_else(|| format!("unsupported signature algorithm {}", self.sig_alg))?;
        let key = parse_key(issuer_spki)?;
        if verify(&key, alg, self.raw.tbs, &self.sig) {
            Ok(())
        } else {
            Err(format!("the signature on \"{}\" is invalid", self.subject_name()))
        }
    }

    fn check_time(&self, now: Option<u64>) -> Result<(), String> {
        let Some(now) = now else { return Ok(()) };
        if now < self.not_before {
            return Err(format!("the certificate for \"{}\" is not valid until {} (this computer's clock says {})",
                self.subject_name(), fmt_date(self.not_before), fmt_date(now)));
        }
        if now > self.not_after {
            return Err(format!("the certificate for \"{}\" expired on {} (this computer's clock says {})",
                self.subject_name(), fmt_date(self.not_after), fmt_date(now)));
        }
        Ok(())
    }

    /// Checks on a certificate used to sign others. `below` counts the
    /// intermediates between it and the server certificate.
    fn check_issuer_role(&self, below: usize) -> Result<(), String> {
        let name = self.subject_name();
        match self.basic {
            Some((true, len)) => {
                if let Some(len) = len {
                    if below > len as usize {
                        return Err(format!("\"{}\" may not issue certificates this deep in a chain", name));
                    }
                }
            }
            _ => return Err(format!("\"{}\" is not a certificate authority", name)),
        }
        if self.key_cert_sign == Some(false) {
            return Err(format!("\"{}\" is not allowed to sign certificates", name));
        }
        if self.server_auth == Some(false) {
            return Err(format!("\"{}\" is not allowed to issue certificates for web sites", name));
        }
        Ok(())
    }
}

// ── Names ────────────────────────────────────────────────────────────────────

/// RFC 6125 matching: exact (case-insensitive), or a `*.` wildcard standing
/// for exactly one leftmost label, never directly under a public suffix-ish
/// single label (`*.com`).
fn name_matches(pattern: &str, host: &str) -> bool {
    let p = pattern.trim_end_matches('.');
    if let Some(rest) = p.strip_prefix("*.") {
        if rest.contains('*') || !rest.contains('.') { return false; }
        match host.split_once('.') {
            Some((label, hrest)) => !label.is_empty() && hrest == rest,
            None => false,
        }
    } else {
        !p.contains('*') && p == host
    }
}

/// Whether `name` falls within a dNSName constraint: "example.com" covers it
/// and its subdomains, ".example.com" only subdomains.
fn within(name: &str, constraint: &str) -> bool {
    let name = name.trim_start_matches("*.");
    if constraint.is_empty() { return true; }
    if let Some(dot) = constraint.strip_prefix('.') {
        return name.ends_with(constraint) && name.len() > dot.len() + 1;
    }
    name == constraint || (name.ends_with(constraint)
        && name.as_bytes()[name.len() - constraint.len() - 1] == b'.')
}

fn ipv4(host: &str) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut parts = host.split('.');
    for b in out.iter_mut() {
        *b = parts.next()?.parse().ok()?;
    }
    if parts.next().is_some() { None } else { Some(out) }
}

/// "a.com, b.com and 3 more", for messages.
fn list_names(names: &[String]) -> String {
    let shown: Vec<&str> = names.iter().take(3).map(|s| s.as_str()).collect();
    let mut s = shown.join(", ");
    if names.len() > 3 { s.push_str(&format!(" and {} more", names.len() - 3)); }
    s
}

// ── Chain building ───────────────────────────────────────────────────────────

/// What a successful verification established, for the status bar.
pub struct Verified {
    /// The root CA the chain ends at.
    pub root: String,
    /// Whether certificate dates were checked (false without a clock).
    pub time_checked: bool,
}

struct Chain<'a> {
    leaf_names: &'a [String],
    presented: &'a [&'a [u8]],
    now: Option<u64>,
}

impl Chain<'_> {
    fn check_constraints(&self, ca: &Cert) -> Result<(), String> {
        for n in self.leaf_names {
            if !ca.permitted_dns.is_empty() && !ca.permitted_dns.iter().any(|c| within(n, c)) {
                return Err(format!("\"{}\" is not allowed to issue a certificate for {}", ca.subject_name(), n));
            }
            if ca.excluded_dns.iter().any(|c| within(n, c)) {
                return Err(format!("\"{}\" is forbidden to issue a certificate for {}", ca.subject_name(), n));
            }
        }
        Ok(())
    }

    /// Find a path from `child` to a trusted root. `below` counts the
    /// intermediates already between `child` and the server certificate;
    /// `used` marks presented certificates already on the path.
    fn extend(&self, child: &Cert, below: usize, used: u32) -> Result<String, String> {
        if below > MAX_INTERMEDIATES {
            return Err("the certificate chain is too long".to_string());
        }
        let mut err = None;

        // A trusted root first: servers often also send a cross-signed
        // copy of the root, which may have expired, and it is not needed.
        for root in der_certs(ROOTS) {
            let Some(r) = raw_parts(root) else { continue };
            if r.subject != child.raw.issuer { continue; }
            let res = child.signed_by(r.spki).and_then(|_| {
                // Only a root's constraints matter, not its dates (as in
                // browsers: a root is trusted for as long as it is listed).
                let rc = Cert::parse(root)?;
                if let Some((_, Some(len))) = rc.basic {
                    if below > len as usize {
                        return Err(format!("\"{}\" may not issue certificates this deep in a chain", rc.subject_name()));
                    }
                }
                self.check_constraints(&rc)?;
                Ok(rc.subject_name())
            });
            match res {
                Ok(name) => return Ok(name),
                Err(e) => err = Some(e),
            }
        }

        for (i, der) in self.presented.iter().enumerate().skip(1) {
            if used & (1 << i) != 0 { continue; }
            let Some(r) = raw_parts(der) else { continue };
            if r.subject != child.raw.issuer { continue; }
            let res = Cert::parse(der).and_then(|ca| {
                ca.check_issuer_role(below)?;
                ca.check_time(self.now)?;
                child.signed_by(ca.raw.spki)?;
                self.check_constraints(&ca)?;
                self.extend(&ca, below + 1, used | (1 << i))
            });
            match res {
                Ok(root) => return Ok(root),
                Err(e) => err = Some(e),
            }
        }

        Err(err.unwrap_or_else(|| {
            if child.raw.issuer == child.raw.subject {
                format!("\"{}\" is self-signed and not trusted", child.subject_name())
            } else {
                format!("it was issued by \"{}\", which is not a trusted authority", child.issuer_name())
            }
        }))
    }
}

/// Verify a server's certificate chain (leaf first, as sent in TLS) for
/// `host` at Unix time `now` (`None`: skip date checks).
pub fn verify_server_chain(chain: &[&[u8]], host: &str, now: Option<u64>) -> Result<Verified, String> {
    let leaf_der = chain.first().ok_or("the server sent no certificate")?;
    if chain.len() > 31 { return Err("the server sent too many certificates".to_string()); }
    let leaf = Cert::parse(leaf_der)?;
    let host = host.trim_end_matches('.').to_ascii_lowercase();

    if let Some(ip) = ipv4(&host) {
        if !leaf.ip_addrs.iter().any(|a| a[..] == ip[..]) {
            return Err(format!("the certificate is not valid for the address {}", host));
        }
    } else if !leaf.dns_names.iter().any(|p| name_matches(p, &host)) {
        return Err(if leaf.dns_names.is_empty() {
            format!("the certificate names no web site, so it is not valid for {}", host)
        } else {
            format!("the certificate is for {}, not {}", list_names(&leaf.dns_names), host)
        });
    }
    leaf.check_time(now)?;

    // Build the chain before the role checks, so an untrusted self-signed
    // certificate is reported as that rather than as a CA misuse.
    let ctx = Chain { leaf_names: &leaf.dns_names, presented: chain, now };
    let root = ctx.extend(&leaf, 0, 1)?;
    if matches!(leaf.basic, Some((true, _))) {
        return Err("the server presented a CA certificate as its own".to_string());
    }
    if leaf.server_auth == Some(false) {
        return Err("the certificate is not meant for web servers".to_string());
    }
    Ok(Verified { root, time_checked: now.is_some() })
}

/// Verify a TLS 1.3 CertificateVerify signature over `msg` with the leaf
/// certificate's key.
pub fn verify_handshake_signature(leaf: &[u8], scheme: SignatureScheme, sig: &[u8], msg: &[u8]) -> Result<(), String> {
    let raw = raw_parts(leaf).ok_or("malformed certificate")?;
    let key = parse_key(raw.spki)?;
    // TLS 1.3 ties each ECDSA scheme to its curve and allows only PSS for RSA.
    let alg = match (scheme, &key) {
        (SignatureScheme::EcdsaSecp256r1Sha256, Key::P256(_)) => Alg::Ecdsa(Hash::S256),
        (SignatureScheme::EcdsaSecp384r1Sha384, Key::P384(_)) => Alg::Ecdsa(Hash::S384),
        (SignatureScheme::RsaPssRsaeSha256, Key::Rsa(_)) => Alg::RsaPss(Hash::S256),
        (SignatureScheme::RsaPssRsaeSha384, Key::Rsa(_)) => Alg::RsaPss(Hash::S384),
        (SignatureScheme::RsaPssRsaeSha512, Key::Rsa(_)) => Alg::RsaPss(Hash::S512),
        (s, _) => return Err(format!("the server signed the handshake with an unsupported scheme ({:?})", s)),
    };
    if verify(&key, alg, msg, sig) {
        Ok(())
    } else {
        Err("the server's handshake signature does not match its certificate".to_string())
    }
}

// ── embedded-tls glue ────────────────────────────────────────────────────────

pub struct WebPkiVerifier<CS: TlsCipherSuite> {
    host: Option<String>,
    now: Option<u64>,
    leaf: Option<Vec<u8>>,
    transcript: Option<CS::Hash>,
    /// Why verification failed, in words for the user.
    pub error: Option<String>,
    /// Set once the chain verified.
    pub verified: Option<Verified>,
    /// Set once the handshake signature verified.
    pub signature_ok: bool,
}

impl<CS: TlsCipherSuite> TlsVerifier<CS> for WebPkiVerifier<CS> {
    fn set_hostname_verification(&mut self, hostname: &str) -> Result<(), TlsError> {
        self.host = Some(hostname.to_string());
        Ok(())
    }

    fn verify_certificate(&mut self, transcript: &CS::Hash, cert: CertificateRef) -> Result<(), TlsError> {
        let Some(host) = self.host.as_deref() else {
            self.error = Some("no host name to check the certificate against".to_string());
            return Err(TlsError::InvalidCertificate);
        };
        let chain: Vec<&[u8]> = cert.entries.iter().filter_map(|e| match e {
            CertificateEntryRef::X509(d) => Some(*d),
            _ => None,
        }).collect();
        match verify_server_chain(&chain, host, self.now) {
            Ok(v) => {
                self.verified = Some(v);
                self.leaf = Some(chain[0].to_vec());
                self.transcript = Some(transcript.clone());
                Ok(())
            }
            Err(e) => {
                self.error = Some(e);
                Err(TlsError::InvalidCertificate)
            }
        }
    }

    fn verify_signature(&mut self, verify: CertificateVerifyRef) -> Result<(), TlsError> {
        let (Some(transcript), Some(leaf)) = (self.transcript.take(), self.leaf.as_deref()) else {
            self.error = Some("the server signed the handshake before sending a certificate".to_string());
            return Err(TlsError::InvalidSignature);
        };
        // RFC 8446 §4.4.3: 64 spaces, context string, 0, transcript hash.
        let mut msg = Vec::with_capacity(64 + 34 + 64);
        msg.extend_from_slice(&[0x20; 64]);
        msg.extend_from_slice(b"TLS 1.3, server CertificateVerify\x00");
        msg.extend_from_slice(&transcript.finalize());
        match verify_handshake_signature(leaf, verify.signature_scheme, verify.signature, &msg) {
            Ok(()) => { self.signature_ok = true; Ok(()) }
            Err(e) => { self.error = Some(e); Err(TlsError::InvalidSignature) }
        }
    }
}

/// A crypto provider that verifies the server (unlike embedded-tls's
/// `UnsecureProvider`).
pub struct VerifyingProvider<CS: TlsCipherSuite, R> {
    rng: R,
    pub verifier: WebPkiVerifier<CS>,
}

impl<CS: TlsCipherSuite, R: CryptoRngCore> VerifyingProvider<CS, R> {
    pub fn new(rng: R, now: Option<u64>) -> Self {
        VerifyingProvider {
            rng,
            verifier: WebPkiVerifier {
                host: None, now, leaf: None, transcript: None,
                error: None, verified: None, signature_ok: false,
            },
        }
    }

    /// True only if both the chain and the handshake signature verified.
    pub fn authenticated(&self) -> bool {
        self.verifier.verified.is_some() && self.verifier.signature_ok
    }
}

impl<CS: TlsCipherSuite, R: CryptoRngCore> CryptoProvider for VerifyingProvider<CS, R> {
    type CipherSuite = CS;
    type Signature = p256::ecdsa::DerSignature;

    fn rng(&mut self) -> impl CryptoRngCore {
        &mut self.rng
    }

    fn verifier(&mut self) -> Result<&mut impl TlsVerifier<CS>, TlsError> {
        Ok(&mut self.verifier)
    }
}

// ── Dates ────────────────────────────────────────────────────────────────────

/// "2026-03-01" for a Unix time (Howard Hinnant's `civil_from_days`).
pub fn fmt_date(t: u64) -> String {
    let z = (t / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{:04}-{:02}-{:02}", y, m, d)
}
