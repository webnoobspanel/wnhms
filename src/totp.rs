//! Time-based one-time passwords (RFC 6238: HMAC-SHA1, 30 seconds, 6 digits), as authenticator apps use them.

use anyhow::{anyhow, Result};
use hmac::{Hmac, KeyInit, Mac};

const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
const STEP_SECS: u64 = 30;

fn base32(bytes: &[u8]) -> String {
    let (mut out, mut buffer, mut bits) = (String::new(), 0u32, 0);
    for &b in bytes {
        buffer = buffer << 8 | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[(buffer >> bits) as usize & 31] as char);
        }
    }
    if bits > 0 {
        out.push(ALPHABET[(buffer << (5 - bits)) as usize & 31] as char);
    }
    out
}

fn unbase32(text: &str) -> Option<Vec<u8>> {
    let (mut out, mut buffer, mut bits) = (Vec::new(), 0u32, 0);
    for c in text.bytes() {
        buffer = buffer << 5 | ALPHABET.iter().position(|a| *a == c.to_ascii_uppercase())? as u32;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

/// A fresh 160-bit secret, base32 as authenticator apps expect it.
pub fn new_secret() -> Result<String> {
    let mut bytes = [0u8; 20];
    getrandom::fill(&mut bytes).map_err(|e| anyhow!("no randomness: {e}"))?;
    Ok(base32(&bytes))
}

fn code(secret: &[u8], step: u64) -> String {
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(secret).expect("HMAC takes keys of any length");
    mac.update(&step.to_be_bytes());
    let hash = mac.finalize().into_bytes();
    let at = (hash[19] & 15) as usize;
    let number = u32::from_be_bytes([hash[at], hash[at + 1], hash[at + 2], hash[at + 3]]) & 0x7fff_ffff;
    format!("{:06}", number % 1_000_000)
}

/// The code an authenticator app shows right now.
#[cfg(test)]
pub fn current(secret: &str, now_unix: u64) -> String {
    code(&unbase32(secret).unwrap(), now_unix / STEP_SECS)
}

/// Checks a code against the current 30-second step and its neighbours (clocks drift).
/// Returns the step it matched; store it and pass it back as `last_step` so a code works only once.
pub fn verify(secret: &str, input: &str, now_unix: u64, last_step: u64) -> Option<u64> {
    let secret = unbase32(secret)?;
    let input: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    let now = now_unix / STEP_SECS;
    (now.saturating_sub(1)..=now + 1).find(|step| *step > last_step && code(&secret, *step) == input)
}

/// The otpauth:// link an authenticator app reads from the QR code.
pub fn uri(issuer: &str, account: &str, secret: &str) -> String {
    let enc = |text: &str| -> String {
        text.bytes()
            .map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") })
            .collect()
    };
    format!("otpauth://totp/{}:{}?secret={secret}&issuer={}", enc(issuer), enc(account), enc(issuer))
}

/// The link as a QR code, as an inline `<svg>` element.
pub fn qr_svg(uri: &str) -> Result<String> {
    let svg = qrcode::QrCode::new(uri).map_err(|e| anyhow!("QR code: {e:?}"))?.render::<qrcode::render::svg::Color>().min_dimensions(220, 220).build();
    // Drop the XML declaration: the SVG goes into an HTML page.
    Ok(svg[svg.find("<svg").unwrap_or(0)..].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc_6238_vectors_and_single_use() {
        let secret = base32(b"12345678901234567890");
        assert_eq!(secret, "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
        assert_eq!(unbase32(&secret.to_lowercase()).unwrap(), b"12345678901234567890");
        assert_eq!(code(b"12345678901234567890", 59 / 30), "287082");
        assert_eq!(code(b"12345678901234567890", 1111111109 / 30), "081804");

        assert_eq!(verify(&secret, "287 082", 59, 0), Some(1));
        assert_eq!(verify(&secret, "287082", 59 + 30, 0), Some(1), "one step of clock drift is fine");
        assert_eq!(verify(&secret, "287082", 59 + 90, 0), None, "old codes expire");
        assert_eq!(verify(&secret, "287082", 59, 1), None, "a used code does not work again");
        assert_eq!(verify(&secret, "000000", 59, 0), None);
        assert_eq!(verify("not base32!", "287082", 59, 0), None);

        assert_eq!(new_secret().unwrap().len(), 32);
        assert_eq!(uri("My Host", "a@b.c", "ABC"), "otpauth://totp/My%20Host:a%40b%2Ec?secret=ABC&issuer=My%20Host");
        assert!(qr_svg("otpauth://totp/x").unwrap().starts_with("<svg"));
    }
}
