//! What the key session trusts by itself, with nothing but this binary:
//! keys.json verified with the root public keys, signature files in their
//! canonical form, sources read from a file or https without redirects, and
//! the tarball format `octipus plugin pack` writes.

use crate::records::{is_key_id, ISO_Z, SIGNATURE};
use crate::util::{json, jstr, parse_iso, pretty_nl, safe_int, sha256_hex, sorted_keys, stable, Result};
use anyhow::{anyhow, bail};
use base64::Engine;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::time::Duration;

pub const LIVE_INDEX: &str = "https://plugins.octipus.cc/index.json";
pub const LIVE_KEYS: &str = "https://plugins.octipus.cc/keys.json";
/// The repository whose CI builds the marketplace (never taken from the plan).
pub const GITHUB_REPO: &str = "PatriceA/octipus-plugins";
/// The domain prefix of a keys.json signature (agreed with Octipus's host side).
pub const KEYS_PREFIX: &str = "octipus-marketplace-keys/v1\n";
const ED25519_SPKI_PREFIX: [u8; 12] = [0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];
pub const DAY_MS: i64 = 86_400_000;
pub const KEYS_MAX_DAYS: i64 = 90;
pub use crate::index_v2::INDEX_MAX_DAYS;

/// Why `doc.expires` is not a time after `doc.generatedAt` and at most `max_days` after it.
pub fn expires_problem(doc: &Value, max_days: i64) -> Option<String> {
    let Some(exp) = doc.get("expires").and_then(Value::as_str).filter(|e| ISO_Z.is_match(e)) else {
        return Some("expires is required: an ISO time (…Z)".into());
    };
    let Some(gen) = doc.get("generatedAt").and_then(Value::as_str).filter(|g| ISO_Z.is_match(g)) else {
        return Some("generatedAt must be an ISO time (…Z)".into());
    };
    let life = match (parse_iso(exp), parse_iso(gen)) {
        (Some(e), Some(g)) => Some(e - g),
        _ => None,
    };
    if !life.is_some_and(|l| l > 0) {
        return Some("expires must be after generatedAt".into());
    }
    if life.unwrap() > max_days * DAY_MS {
        return Some(format!("expires is more than {max_days} days after generatedAt: hosts refuse it"));
    }
    None
}

/// A relative path from a plan or a tarball: no `..`, nothing absolute, no backslash, no control character.
pub fn safe_rel<'a>(p: &'a str, what: &str) -> Result<&'a str> {
    let bad = p.is_empty()
        || crate::util::js_len(p) > 1024
        || p.chars().any(|c| (c as u32) < 0x20 || c == '\u{7f}' || c == '\\')
        || p.starts_with('/')
        || p.split('/').any(|s| s.is_empty() || s == "." || s == "..");
    if bad {
        bail!("{what} {} is not a safe relative path", jstr(crate::util::js_slice(p, 200)));
    }
    Ok(p)
}

/// Read a regular file without following a link at its last component.
pub fn read_regular(file: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    let shown = file.display();
    let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(file).map_err(|e| {
        if e.raw_os_error() == Some(libc::ELOOP) {
            anyhow!("{shown} is a symbolic link")
        } else {
            crate::util::node_err(&e, "open", file)
        }
    })?;
    let st = f.metadata()?;
    if !st.is_file() {
        bail!("{shown} is not a regular file");
    }
    if st.len() > max_bytes {
        bail!("{shown} is larger than {max_bytes} bytes");
    }
    let mut buf = Vec::with_capacity(st.len() as usize);
    (&f).take(st.len()).read_to_end(&mut buf)?;
    if buf.len() as u64 != st.len() {
        bail!("{shown} changed while it was read");
    }
    Ok(buf)
}

/// Bytes from a file or an https URL (no redirects), at most `max_bytes`.
pub fn read_source(spec: &str, max_bytes: u64) -> Result<Vec<u8>> {
    if spec.starts_with("https://") {
        let agent = ureq::AgentBuilder::new().redirects(0).timeout(Duration::from_secs(30)).build();
        let res = match agent.get(spec).set("accept", "application/json").call() {
            Ok(r) => r,
            Err(ureq::Error::Status(code, _)) => bail!("{spec}: HTTP {code}"),
            Err(e) => bail!("{spec}: {e}"),
        };
        if !(200..300).contains(&res.status()) {
            bail!("{spec}: HTTP {}", res.status());
        }
        let mut buf = Vec::new();
        res.into_reader().take(max_bytes + 1).read_to_end(&mut buf)?;
        if buf.len() as u64 > max_bytes {
            bail!("{spec} is larger than {max_bytes} bytes");
        }
        return Ok(buf);
    }
    let scheme = spec.find(':').is_some_and(|i| {
        let s = &spec[..i];
        s.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) && s.chars().all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    });
    if scheme {
        bail!("{spec}: only a file or an https:// URL");
    }
    read_regular(&std::path::absolute(spec)?, max_bytes)
}

/// A public key and its id: `ed25519:<sha256 hex of the raw 32 bytes>`.
pub struct PublicKey {
    pub key: VerifyingKey,
    pub key_id: String,
}

/// The key of a PEM (SPKI) Ed25519 public key.
pub fn fingerprint(pem: &str) -> Result<PublicKey> {
    let body: String = pem
        .lines()
        .map(str::trim)
        .skip_while(|l| *l != "-----BEGIN PUBLIC KEY-----")
        .skip(1)
        .take_while(|l| *l != "-----END PUBLIC KEY-----")
        .collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(body.as_bytes())
        .ok()
        .filter(|d| !d.is_empty() && pem.contains("-----END PUBLIC KEY-----"));
    let Some(der) = der else { bail!("not a readable public key: no PEM public key") };
    if der.len() != 44 || der[..12] != ED25519_SPKI_PREFIX {
        bail!("not an Ed25519 public key");
    }
    let raw: [u8; 32] = der[12..].try_into().unwrap();
    let key = VerifyingKey::from_bytes(&raw).map_err(|e| anyhow!("not a readable public key: {e}"))?;
    Ok(PublicKey {
        key,
        key_id: format!("ed25519:{}", sha256_hex(&raw)),
    })
}

/// A signature file in its canonical form only (as `octipus plugin sign` writes it).
pub fn parse_sig(text: &str) -> Result<Value> {
    let s: Value = serde_json::from_str(text).map_err(|_| anyhow!("a signature file is not JSON"))?;
    let ok = s.as_object().is_some_and(|o| o.keys().cloned().collect::<Vec<_>>().join(",") == "alg,keyId,signature")
        && s["alg"] == "ed25519"
        && s["keyId"].as_str().is_some_and(is_key_id)
        && s["signature"].as_str().is_some_and(|x| SIGNATURE.is_match(x));
    if !ok {
        bail!("a signature file must be exactly {{ alg: \"ed25519\", keyId, signature }}");
    }
    if pretty_nl(&json!({ "alg": s["alg"], "keyId": s["keyId"], "signature": s["signature"] })) != text {
        bail!("a signature file is not in its canonical form");
    }
    Ok(s)
}

/// The bytes a keys.json signature is made over.
pub fn keys_message(bytes: &[u8]) -> Vec<u8> {
    format!("{KEYS_PREFIX}sha256:{}", sha256_hex(bytes)).into_bytes()
}

fn cut(s: String, n: usize) -> String {
    crate::util::js_slice(&s, n).to_string()
}

/// Check a parsed keys.json strictly.
pub fn check_keys_doc(doc: &Value) -> Result<()> {
    if sorted_keys(doc) != "expires,generatedAt,revokedKeys,schema,signingKeys,version" {
        bail!("keys.json must have exactly schema, version, generatedAt, expires, signingKeys and revokedKeys");
    }
    if doc["schema"] != 1 {
        bail!("keys.json: schema must be 1");
    }
    if !safe_int(&doc["version"]).is_some_and(|v| v >= 1) {
        bail!("keys.json: version must be a positive integer");
    }
    if !doc["generatedAt"].as_str().is_some_and(|g| ISO_Z.is_match(g)) {
        bail!("keys.json: generatedAt must be an ISO time (…Z)");
    }
    if let Some(ep) = expires_problem(doc, KEYS_MAX_DAYS) {
        bail!("keys.json: {ep}");
    }
    let (Some(signing), Some(revoked)) = (doc["signingKeys"].as_array(), doc["revokedKeys"].as_array()) else {
        bail!("keys.json: signingKeys and revokedKeys must be lists")
    };
    let mut ids = BTreeSet::new();
    for k in signing {
        let keys = sorted_keys(k);
        if keys != "keyId,publicKey" && keys != "keyId,notAfter,publicKey" {
            bail!("keys.json: a signing key is {{ keyId, publicKey, notAfter? }}: {}", cut(stable(Some(k)), 200));
        }
        let id = crate::js::tl(k.get("keyId"));
        if !k["publicKey"].as_str().is_some_and(|p| fingerprint(p).is_ok_and(|f| Some(f.key_id.as_str()) == k["keyId"].as_str())) {
            // A key that is not a key stops here with its own message, as the JavaScript did.
            if let Some(p) = k["publicKey"].as_str() {
                fingerprint(p)?;
            }
            bail!("keys.json: {id} does not match its publicKey");
        }
        if k.get("notAfter").is_some() && !k["notAfter"].as_str().is_some_and(|n| ISO_Z.is_match(n)) {
            bail!("keys.json: {id}: notAfter must be an ISO time (…Z)");
        }
        if !ids.insert(id.clone()) {
            bail!("keys.json: {id} is listed twice");
        }
    }
    for r in revoked {
        let ok = sorted_keys(r) == "keyId,reason" && r["keyId"].as_str().is_some_and(is_key_id) && r["reason"].as_str().is_some_and(|x| !x.trim().is_empty() && crate::util::js_len(x) <= 300);
        if !ok {
            bail!("keys.json: a revoked key is {{ keyId, reason }}: {}", cut(stable(Some(r)), 200));
        }
        let id = r["keyId"].as_str().unwrap().to_string();
        if ids.contains(&id) {
            bail!("keys.json: {id} is both a signing key and revoked");
        }
        ids.insert(id);
    }
    Ok(())
}

/// A verified keys.json: the document, its root key and the endorsed signing keys.
pub struct VerifiedKeys {
    pub doc: Value,
    pub root_key_id: String,
    /// `{ keyId, publicKey }` of the signing keys not past notAfter.
    pub endorsed: Vec<Value>,
}

/// Verify keys.json (its exact bytes) and keys.json.sig with the root public
/// keys. A keys.json past its `expires` at `now_ms` is refused (pass 0 to read an older one).
pub fn verify_keys_json(bytes: &[u8], sig_text: &str, root_pems: &[String], now_ms: i64) -> Result<VerifiedKeys> {
    if root_pems.is_empty() {
        bail!("no root public key to verify keys.json with");
    }
    let sig = parse_sig(sig_text)?;
    let roots = root_pems.iter().map(|p| fingerprint(p)).collect::<Result<Vec<_>>>()?;
    let key_id = sig["keyId"].as_str().unwrap_or_default();
    let Some(root) = roots.iter().find(|r| r.key_id == key_id) else {
        bail!(
            "keys.json is signed by {key_id}, which is none of the root keys ({})",
            roots.iter().map(|r| r.key_id.as_str()).collect::<Vec<_>>().join(", ")
        );
    };
    if !verify(&root.key, &keys_message(bytes), sig["signature"].as_str().unwrap_or_default()) {
        bail!("keys.json.sig does not verify: keys.json was changed, or the signature is not over it");
    }
    let doc: Value = serde_json::from_slice(bytes).map_err(|_| anyhow!("keys.json is not JSON"))?;
    check_keys_doc(&doc)?;
    let exp = doc["expires"].as_str().unwrap_or_default();
    if parse_iso(exp).is_some_and(|e| e <= now_ms) {
        bail!(
            "keys.json v{} expired at {exp}: hosts refuse it. Sign a new one with the root key (store keys sign) and deploy it.",
            json(&doc["version"])
        );
    }
    let endorsed = doc["signingKeys"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|k| !k.get("notAfter").and_then(Value::as_str).is_some_and(|n| !n.is_empty() && parse_iso(n).is_none_or(|t| t <= now_ms)))
        .map(|k| json!({ "keyId": k["keyId"], "publicKey": k["publicKey"] }))
        .collect();
    Ok(VerifiedKeys {
        doc,
        root_key_id: root.key_id.clone(),
        endorsed,
    })
}

/// Whether `sig_b64` is a valid Ed25519 signature of `msg` by `key`.
pub fn verify(key: &VerifyingKey, msg: &[u8], sig_b64: &str) -> bool {
    let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(sig_b64) else { return false };
    let Ok(sig) = Signature::from_slice(&raw) else { return false };
    key.verify(msg, &sig).is_ok()
}

/// Extract a package tarball (ustar files and directories, pax `path`
/// records) into the empty directory `dest`. Anything else (a link, a device,
/// an unknown pax key, a path leaving the single top directory) stops it.
/// Returns the top directory name.
pub fn extract_tarball(gz: &[u8], dest: &Path) -> Result<String> {
    let mut tar = Vec::new();
    flate2::read::GzDecoder::new(gz)
        .take(260 * 1024 * 1024 + 1)
        .read_to_end(&mut tar)
        .map_err(|e| anyhow!("tarball: {e}"))?;
    if tar.len() > 260 * 1024 * 1024 {
        bail!("Cannot create a Buffer larger than 272629760 bytes");
    }
    let field = |b: &[u8], o: usize, n: usize| -> String {
        let s = &b[o..o + n];
        let z = s.iter().position(|&x| x == 0).unwrap_or(n);
        String::from_utf8_lossy(&s[..z]).into_owned()
    };
    let oct = |b: &[u8], o: usize, n: usize| -> Result<u64> {
        let s = field(b, o, n);
        let s = s.trim();
        if !s.bytes().all(|c| (b'0'..=b'7').contains(&c)) {
            bail!("tarball: a bad number field");
        }
        Ok(if s.is_empty() { 0 } else { u64::from_str_radix(s, 8)? })
    };
    let mut off = 0usize;
    let mut pax_path: Option<String> = None;
    let mut top: Option<String> = None;
    let mut made = BTreeSet::new();
    while off + 512 <= tar.len() {
        let h = &tar[off..off + 512];
        if h.iter().all(|&x| x == 0) {
            break;
        }
        let sum: u64 = (0..512).map(|i| if (148..156).contains(&i) { 32 } else { h[i] as u64 }).sum();
        if sum != oct(h, 148, 8)? {
            bail!("tarball: a header checksum does not match");
        }
        if field(h, 257, 6) != "ustar" {
            bail!("tarball: not ustar");
        }
        let kind = if h[156] == 0 { '0' } else { h[156] as char };
        let size = oct(h, 124, 12)? as usize;
        let end = (off + 512).saturating_add(size).min(tar.len());
        let body = &tar[off + 512..end];
        if body.len() != size {
            bail!("tarball: truncated");
        }
        off += 512 + size.div_ceil(512) * 512;
        if kind == 'x' {
            let text = String::from_utf8_lossy(body).into_owned();
            let mut i = 0;
            while i < text.len() {
                let sp = text[i..].find(' ').map(|x| x + i);
                let len = sp.and_then(|sp| text[i..sp].parse::<usize>().ok()).filter(|&l| l > 0);
                let (Some(sp), Some(len)) = (sp, len) else { bail!("tarball: a pax record other than path") };
                let rec = text.get(sp + 1..(i + len).saturating_sub(1)).unwrap_or("");
                let Some(("path", v)) = rec.split_once('=') else { bail!("tarball: a pax record other than path") };
                pax_path = Some(v.to_string());
                i += len;
            }
            continue;
        }
        let prefix = field(h, 345, 155);
        let mut path = pax_path
            .take()
            .unwrap_or_else(|| if prefix.is_empty() { field(h, 0, 100) } else { format!("{prefix}/{}", field(h, 0, 100)) });
        if kind == '5' && path.ends_with('/') {
            path.pop();
        }
        safe_rel(&path, "tarball entry")?;
        let first = path.split('/').next().unwrap().to_string();
        let top_name = top.get_or_insert_with(|| first.clone()).clone();
        if first != top_name {
            bail!("tarball: entries outside its one top directory");
        }
        let parent = path.rsplit_once('/').map(|(p, _)| p.to_string()).unwrap_or_default();
        if !parent.is_empty() && !made.contains(&parent) {
            bail!("tarball: {path} comes before its directory");
        }
        match kind {
            '5' => {
                std::fs::DirBuilder::new()
                    .mode(0o755)
                    .create(dest.join(&path))
                    .map_err(|e| crate::util::node_err(&e, "mkdir", &dest.join(&path)))?;
                made.insert(path);
            }
            '0' => {
                if path == top_name {
                    bail!("tarball: a file at the top");
                }
                let mode = if oct(h, 100, 8)? & 0o111 != 0 { 0o755 } else { 0o644 };
                crate::safe_fs::write_new(&dest.join(&path), body, mode)?;
            }
            other => bail!("tarball: {path} is of type {}; only files and directories are accepted", jstr(&other.to_string())),
        }
    }
    match top {
        Some(t) if made.contains(&t) => Ok(t),
        _ => bail!("tarball: no top directory"),
    }
}
