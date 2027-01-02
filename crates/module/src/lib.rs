//! The protocol between the webnoobs billing core and provisioning modules.
//!
//! The core POSTs a [`Request`] as JSON to the module's URL with the header
//! `X-Webnoobs-Signature: t=<unix time>,v1=<hex>`, where the hex part is HMAC-SHA256 over
//! `"<t>.<body>"` with the shared secret. The module answers 2xx, optionally with a
//! [`Response`] body, or any other status with a plain-text error for the admin.

use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;

pub const SIGNATURE_HEADER: &str = "x-webnoobs-signature";
/// Requests older or newer than this many seconds are refused, which limits replaying a recorded request.
pub const MAX_SKEW_SECS: i64 = 300;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Create,
    Suspend,
    Unsuspend,
    Terminate,
    /// Issue new credentials for a running service and return them in `data`.
    Password,
    /// A running service was paid for another period. Matters where something outside has to
    /// be renewed too (a domain at the registry, a licence); everyone else just answers 2xx.
    Renew,
    /// The service moved to another product of the same module: `product` and `config` are the
    /// new ones. Adjust what depends on them (plan, limits).
    Change,
    /// An action of the module's own that the client starts from the service page. The module
    /// offers it in `data["_actions"]`; its name and the client's input arrive in
    /// `ServiceCtx::custom_action` and `custom_input`.
    Custom,
}

impl Action {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "create" => Self::Create,
            "suspend" => Self::Suspend,
            "unsuspend" => Self::Unsuspend,
            "terminate" => Self::Terminate,
            "password" => Self::Password,
            "custom" => Self::Custom,
            "change" => Self::Change,
            "renew" => Self::Renew,
            _ => return None,
        })
    }

    /// Service status after the action succeeded.
    pub fn status(self) -> &'static str {
        match self {
            Self::Create | Self::Unsuspend | Self::Password | Self::Custom | Self::Change | Self::Renew => "active",
            Self::Suspend => "suspended",
            Self::Terminate => "cancelled",
        }
    }

    /// Whether the action makes sense for a service in `status`.
    pub fn allowed_from(self, status: &str) -> bool {
        match self {
            Self::Create => status == "pending",
            Self::Suspend => status == "active",
            Self::Unsuspend => status == "suspended",
            Self::Terminate => status != "cancelled",
            Self::Password | Self::Custom | Self::Change | Self::Renew => status == "active",
        }
    }
}

/// Everything a module gets to know about the service it acts on.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServiceCtx {
    pub service_id: i64,
    /// Full module key of the product, e.g. `manual` or `http:panel`.
    pub module: String,
    pub client_id: i64,
    pub client_email: String,
    pub client_name: String,
    pub product: String,
    /// What the client entered at order (domain, hostname, ...); empty if the product asks nothing.
    pub label: String,
    /// The product's module configuration (plan name, disk size, ...), set by the admin.
    pub config: Value,
    /// What the module returned earlier (account name, VM id, ...).
    pub data: Value,
    /// For `Action::Custom`: which of the module's own actions to run, and what the client typed.
    #[serde(default)]
    pub custom_action: String,
    #[serde(default)]
    pub custom_input: String,
    /// Language of whoever asked for the action (`en`, `de`, `de-du`, ...), for the error messages
    /// they get to read.
    #[serde(default)]
    pub language: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Request {
    pub action: Action,
    pub service: ServiceCtx,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Response {
    /// A JSON object that replaces the service's stored data; the client sees it on the service page.
    /// Omit it to keep what is stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || !s.is_ascii() {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

fn mac(secret: &str, t: &str, body: &[u8]) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac takes any key length");
    mac.update(t.as_bytes());
    mac.update(b".");
    mac.update(body);
    mac
}

/// How many `v1=` values of one header are looked at. Two are in use while a secret is rotated.
const MAX_SIGNATURES: usize = 8;

/// The header value for a request sent at unix time `t`.
pub fn sign(secret: &str, t: i64, body: &[u8]) -> String {
    format!("t={t},v1={}", hex(&mac(secret, &t.to_string(), body).finalize().into_bytes()))
}

/// Checks a `t=<timestamp>,v1=<hex>[,v1=...]` header against the body, in constant time.
/// An empty secret never verifies. This is also the scheme Stripe uses for its webhooks.
pub fn signature_ok(secret: &str, header: &str, body: &[u8], now: i64) -> bool {
    let fields = || header.split(',').filter_map(|f| f.split_once('='));
    let Some(t) = fields().find(|(k, _)| *k == "t").map(|(_, v)| v) else { return false };
    if secret.is_empty() || t.parse::<i64>().map_or(true, |t| now.abs_diff(t) > MAX_SKEW_SECS as u64) {
        return false;
    }
    // Hashed once, whatever the header holds: the header is the sender's, and thousands of `v1=`
    // fields each hashing a large body again would keep the receiver busy for minutes, unsigned.
    let mac = mac(secret, t, body);
    fields()
        .filter(|(k, _)| *k == "v1")
        .take(MAX_SIGNATURES)
        .any(|(_, sig)| unhex(sig).is_some_and(|sig| mac.clone().verify_slice(&sig).is_ok()))
}

pub fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// A failure worded for the client ("This domain is already in use"). A module answers it with
/// status 400 and the text as body. Any other failure is for the team: its text may hold command
/// lines, paths and other sites' names, so the client gets a neutral sentence instead.
#[derive(Debug)]
pub struct ForClient(pub String);

impl std::fmt::Display for ForClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ForClient {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures() {
        let body = br#"{"type":"x"}"#;
        let good = sign("whsec", 1000, body);
        assert!(signature_ok("whsec", &good, body, 1100));
        assert!(!signature_ok("whsec", &good, body, 2000), "too old");
        // A time from the far end of the number range is refused like any other wrong one, without an overflow.
        assert!(!signature_ok("whsec", "t=-9223372036854775808,v1=00", body, 1100) && !signature_ok("whsec", "t=9223372036854775807,v1=00", body, -5));
        assert!(!signature_ok("other", &good, body, 1100), "wrong secret");
        assert!(!signature_ok("whsec", &good, b"{}", 1100), "tampered body");
        assert!(!signature_ok("", &sign("", 1000, body), body, 1000), "unconfigured secret");
        assert!(!signature_ok("whsec", "garbage", body, 1000));
        assert!(!signature_ok("whsec", "t=1000,v1=zz", body, 1000));
        // A second signature (secret rotation) still counts; a header stuffed with fields costs one hash.
        assert!(signature_ok("whsec", &good.replace(",v1=", ",v1=00,v1="), body, 1100));
        let big = vec![b'x'; 2_000_000];
        let stuffed = format!("t=1000{}", ",v1=".repeat(100_000));
        let started = std::time::Instant::now();
        assert!(!signature_ok("whsec", &stuffed, &big, 1000));
        assert!(started.elapsed().as_secs() < 5, "hashed the body once per field");
    }

    #[test]
    fn known_vector() {
        // Fixed so modules in other languages can test against it.
        assert_eq!(
            sign("secret", 1700000000, b"{}"),
            "t=1700000000,v1=b8569b78799ff9e3cbff0fc2d63a33a2b57f3282abd07c37ae5e8e7d79a5f163"
        );
        assert_eq!(unhex("00ff10"), Some(vec![0, 255, 16]));
        assert_eq!(unhex("0"), None);
    }
}
