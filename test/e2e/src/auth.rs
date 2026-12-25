//! Generated credentials, config file entries and certificates.

use std::fs;
use std::num::NonZeroU32;
use std::path::Path;

use anyhow::{Context, Result};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use aws_lc_rs::{digest, pbkdf2};
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;

pub const READ_SCOPES: &[&str] = &["query:execute", "transaction:manage"];
pub const WRITE_SCOPES: &[&str] = &["query:execute", "query:mutate", "transaction:manage"];

pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("system randomness");
    bytes
}

pub fn secret() -> String {
    BASE64_URL_SAFE_NO_PAD.encode(random::<32>())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A `[users]` entry holding the verifier of `password`.
pub fn user(name: &str, password: &str) -> String {
    let salt = random::<16>();
    let iterations = 10_000;
    let mut hash = [0; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(iterations).expect("a positive count"),
        &salt,
        password.as_bytes(),
        &mut hash,
    );
    format!(
        "\n[users.{name}]\npassword_hash = \"{}\"\nsalt = {salt:?}\niterations = {iterations}\n",
        hex(&hash)
    )
}

/// A `[tokens]` entry holding the digest of `token`.
pub fn token(name: &str, token: &str, subject: &str, scopes: &[&str]) -> String {
    let digest = digest::digest(&digest::SHA256, token.as_bytes());
    format!(
        "\n[tokens.{name}]\nsha256 = \"{}\"\nsubject = \"{subject}\"\nscopes = {scopes:?}\n",
        hex(digest.as_ref())
    )
}

pub const TLS: &str = "\n[tls]\ncert = \"server.crt\"\nkey = \"server.key\"\n";

/// Write a file only its owner can read and return its path as text.
pub fn write_private(path: &Path, contents: &str) -> Result<String> {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, contents)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(path.to_str().context("a UTF-8 path")?.to_owned())
}

pub struct Certificate {
    pub certificate: String,
    pub key: String,
}

/// A self-signed server certificate, which clients trust directly.
pub fn certificate(names: &[&str]) -> Result<Certificate> {
    let names: Vec<_> = names.iter().map(|&name| name.to_owned()).collect();
    let generated = rcgen::generate_simple_self_signed(names)?;
    Ok(Certificate {
        certificate: generated.cert.pem(),
        key: generated.key_pair.serialize_pem(),
    })
}

impl Certificate {
    pub fn write(&self, directory: &Path) -> Result<()> {
        write_private(&directory.join("server.crt"), &self.certificate)?;
        write_private(&directory.join("server.key"), &self.key)?;
        Ok(())
    }
}
