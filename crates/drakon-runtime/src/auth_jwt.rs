//! RS256 signing for Google service-account credentials, with no crypto dependency.
//!
//! A service-account JSON holds a PEM PKCS#8 RSA private key. [`rsa_public_numbers`] validates the DER structure of
//! the private key up front, and `openssl dgst -sha256 -sign` produces the PKCS#1 v1.5 RS256 signature for the
//! `{"alg":"RS256","typ":"JWT"}` assertion.

use crate::auth::{b64url, token_urlsafe};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const OPENSSL_TIMEOUT: Duration = Duration::from_secs(15);

/// Decode a base64 body (standard alphabet, optional padding, line breaks allowed).
fn b64_decode(text: &str) -> Result<Vec<u8>, String> {
    use base64::Engine;
    let clean: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let padded = format!("{clean}{}", "=".repeat((4 - clean.len() % 4) % 4));
    base64::engine::general_purpose::STANDARD
        .decode(padded)
        .map_err(|e| e.to_string())
}

/// Read a DER length at *i*; returns (length, next index).
fn der_len(bytes: &[u8], i: usize) -> Result<(usize, usize), String> {
    let first = *bytes.get(i).ok_or("truncated DER")? as usize;
    if first < 0x80 {
        return Ok((first, i + 1));
    }
    let count = first & 0x7f;
    if count == 0 || count > std::mem::size_of::<usize>() {
        return Err("unsupported DER length".into());
    }
    let mut len = 0usize;
    for k in 0..count {
        len = (len << 8) | *bytes.get(i + 1 + k).ok_or("truncated DER length")? as usize;
    }
    Ok((len, i + 1 + count))
}

/// Read one DER element: (tag, value, next index).
fn der_element(bytes: &[u8], i: usize) -> Result<(u8, &[u8], usize), String> {
    let tag = *bytes.get(i).ok_or("truncated DER")?;
    let (len, start) = der_len(bytes, i + 1)?;
    let end = start.checked_add(len).ok_or("bad DER length")?;
    let value = bytes.get(start..end).ok_or("truncated DER value")?;
    Ok((tag, value, end))
}

/// (modulus, exponent) from a PEM PKCS#1 or PKCS#8 RSA private key.
pub fn rsa_public_numbers(pem: &str) -> Result<(Vec<u8>, Vec<u8>), String> {
    let body: String = pem
        .lines()
        .filter(|l| !l.trim_start().starts_with("-----"))
        .collect::<Vec<_>>()
        .join("");
    if body.is_empty() {
        return Err("the service account's private key is empty".into());
    }
    let der = b64_decode(&body)?;
    let (tag, outer, _) = der_element(&der, 0)?;
    if tag != 0x30 {
        return Err("the private key is not a DER sequence".into());
    }
    // Both formats start with an INTEGER version.
    let (tag, _version, next) = der_element(outer, 0)?;
    if tag != 0x02 {
        return Err("malformed RSA key".into());
    }
    let (tag, second, second_end) = der_element(outer, next)?;
    let key = match tag {
        // PKCS#8 PrivateKeyInfo: version, AlgorithmIdentifier, then the key as an OCTET STRING.
        0x30 => {
            let (tag, octets, _) = der_element(outer, second_end)?;
            if tag != 0x04 {
                return Err("the private key has no key material".into());
            }
            let (tag, inner, _) = der_element(octets, 0)?;
            if tag != 0x30 {
                return Err("the key material is not an RSA key".into());
            }
            inner.to_vec()
        }
        // PKCS#1 RSAPrivateKey: the version is already read; `second` is the modulus.
        0x02 => {
            let (tag, exponent, _) = der_element(outer, second_end)?;
            if tag != 0x02 {
                return Err("malformed RSA key".into());
            }
            return Ok((trim(second), trim(exponent)));
        }
        _ => return Err("unsupported private key format".into()),
    };
    // RSAPrivateKey ::= SEQUENCE { version, modulus, publicExponent, ... }
    let (_tag, _version, i) = der_element(&key, 0)?;
    let (tag, modulus, i) = der_element(&key, i)?;
    if tag != 0x02 {
        return Err("malformed RSA key".into());
    }
    let (tag, exponent, _) = der_element(&key, i)?;
    if tag != 0x02 {
        return Err("malformed RSA key".into());
    }
    Ok((trim(modulus), trim(exponent)))
}

/// A DER INTEGER's value without its sign byte.
fn trim(value: &[u8]) -> Vec<u8> {
    let mut out = value.to_vec();
    while out.len() > 1 && out[0] == 0 {
        out.remove(0);
    }
    out
}

/// A signed RS256 JWT for a service-account token exchange.
pub fn service_account_assertion(
    email: &str,
    private_key_pem: &str,
    token_uri: &str,
    scope: &str,
) -> Result<String, String> {
    if email.is_empty() {
        return Err("the service account has no client_email".into());
    }
    // Validates the key up front: a PEM that cannot be read fails here with a clear message.
    let _ = rsa_public_numbers(private_key_pem)?;
    let header = serde_json::json!({"alg": "RS256", "typ": "JWT"});
    let now = crate::support::now() as i64;
    let claims = serde_json::json!({
        "iss": email, "sub": email, "aud": token_uri, "scope": scope,
        "iat": now, "exp": now + 3600,
        // A nonce keeps two assertions made in the same second from being byte-identical.
        "jti": token_urlsafe(8),
    });
    let signing_input = format!(
        "{}.{}",
        b64url(serde_json::to_string(&header).unwrap().as_bytes()),
        b64url(serde_json::to_string(&claims).unwrap().as_bytes())
    );
    let signature = openssl_sign(&signing_input, private_key_pem)?;
    Ok(format!("{signing_input}.{}", b64url(&signature)))
}

fn openssl_sign(input: &str, key_pem: &str) -> Result<Vec<u8>, String> {
    openssl_sign_in(&std::env::temp_dir(), input, key_pem)
}

fn openssl_sign_in(temp_root: &std::path::Path, input: &str, key_pem: &str) -> Result<Vec<u8>, String> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("drakon-jwt-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let dir = builder.tempdir_in(temp_root).map_err(|e| e.to_string())?;
    let key_path = dir
        .path()
        .join(format!("key-{}.pem", token_urlsafe(6).replace(['-', '_'], "")));
    let result = (|| -> Result<Vec<u8>, String> {
        {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&key_path).map_err(|e| e.to_string())?;
            f.write_all(key_pem.as_bytes()).map_err(|e| e.to_string())?;
        }
        let mut child = Command::new("openssl")
            .args(["dgst", "-sha256", "-passin", "pass:", "-sign"])
            .arg(&key_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("could not run openssl to sign the Google assertion: {e}"))?;
        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let stdout_task = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut pipe) = stdout_pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        });
        let stderr_task = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut pipe) = stderr_pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        });
        let write_result = match child.stdin.take() {
            Some(mut stdin) => stdin.write_all(input.as_bytes()).map_err(|e| e.to_string()),
            None => Err("openssl stdin".to_string()),
        };
        if let Err(err) = write_result {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_task.join();
            let _ = stderr_task.join();
            return Err(err);
        }
        let deadline = Instant::now() + OPENSSL_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = stdout_task.join();
                        let _ = stderr_task.join();
                        return Err("openssl timed out while signing the Google assertion".into());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_task.join();
                    let _ = stderr_task.join();
                    return Err(e.to_string());
                }
            }
        };
        let stdout = stdout_task.join().unwrap_or_default();
        let stderr = stderr_task.join().unwrap_or_default();
        if !status.success() {
            return Err(format!(
                "openssl could not sign the Google assertion: {}",
                String::from_utf8_lossy(&stderr).trim()
            ));
        }
        Ok(stdout)
    })();
    // The temporary directory (and key inside it) is removed on every path, error included.
    drop(dir);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 2048-bit RSA key generated for these tests (not a credential).
    const KEY: &str = include_str!("../tests/fixtures/service_account_key.pem");

    #[test]
    fn modulus_and_exponent_are_read_from_pkcs8() {
        let (modulus, exponent) = rsa_public_numbers(KEY).unwrap();
        assert_eq!(modulus.len(), 256);
        assert_eq!(modulus[0] & 0x80, 0x80, "the leading byte of a 2048-bit modulus is set");
        assert_eq!(exponent, vec![1, 0, 1]);
    }

    #[test]
    fn assertion_is_three_base64url_parts() {
        let jwt = service_account_assertion(
            "sa@project.iam.gserviceaccount.com",
            KEY,
            "https://oauth2.googleapis.com/token",
            "https://www.googleapis.com/auth/cloud-platform",
        )
        .unwrap();
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        assert!(!parts[2].is_empty());
        let claims = crate::auth::jwt_claims(&jwt).unwrap();
        assert_eq!(claims["iss"], "sa@project.iam.gserviceaccount.com");
        assert_eq!(claims["aud"], "https://oauth2.googleapis.com/token");
        assert!(claims["exp"].as_i64().unwrap() > claims["iat"].as_i64().unwrap());
    }

    #[test]
    fn garbage_keys_are_refused() {
        assert!(rsa_public_numbers("").is_err());
        assert!(rsa_public_numbers("-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----").is_err());
    }

    #[test]
    fn der_len_rejects_indefinite_and_oversized_counts() {
        assert!(der_len(&[0x80], 0).is_err());
        let mut oversized = vec![0x80 | ((std::mem::size_of::<usize>() + 1) as u8)];
        oversized.extend(std::iter::repeat_n(0x01, std::mem::size_of::<usize>() + 1));
        assert!(der_len(&oversized, 0).is_err());
    }

    #[test]
    fn signing_leaves_no_temporary_directory_behind() {
        let root = tempfile::tempdir().unwrap();
        let signature = openssl_sign_in(root.path(), "signing-input", KEY).unwrap();
        assert!(!signature.is_empty());
        let leftovers: Vec<String> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(leftovers.is_empty(), "temporary jwt files left behind: {leftovers:?}");
    }
}
