//! Plugin interface. Payment gateways and provisioning modules implement these traits
//! and are registered in `Plugins::builtin`. See docs/plugins.md.

use crate::settings::Settings;
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use axum::http::HeaderMap;
use serde_json::Value;

pub mod http;

pub use webnoobs_module::{signature_ok, sign, Action, ServiceCtx};

/// Creates/suspends/terminates the real thing behind a service (hosting account, VM, ...).
#[async_trait]
pub trait Provisioner: Send + Sync {
    fn key(&self) -> &str;
    /// Returns `Some(data)` to replace the service's stored data; clients see it on the service page.
    async fn apply(&self, action: Action, ctx: &ServiceCtx, settings: &Settings) -> Result<Option<Value>>;
}

pub struct InvoiceCtx {
    pub id: i64,
    pub number: String,
    pub total_cents: i64,
    pub email: String,
    /// Language of the client looking at the invoice.
    pub lang: String,
    /// Where the gateway sends the client back to.
    pub return_url: String,
    /// The gateway the client saved a payment method at, and its reference there. Empty if none.
    pub pay_gateway: String,
    pub pay_customer: String,
}

impl InvoiceCtx {
    /// The client's saved reference at this gateway.
    pub fn customer(&self, gateway: &str) -> Option<&str> {
        (self.pay_gateway == gateway && !self.pay_customer.is_empty()).then_some(&self.pay_customer)
    }
}

/// A payment reported by a gateway webhook.
#[derive(Debug, PartialEq)]
pub struct Payment {
    pub invoice_id: i64,
    pub amount_cents: i64,
    /// The gateway's reference for charging this client again, if the client saved a payment method.
    pub customer: Option<String>,
    /// The gateway's reference of this payment, for `Gateway::refund`.
    pub reference: Option<String>,
}

/// A way to pay an invoice. Offline gateways show instructions, online gateways redirect
/// to a checkout page and report the payment through their webhook.
#[async_trait]
pub trait Gateway: Send + Sync {
    fn key(&self) -> &str;
    /// English name; shown translated.
    fn name(&self) -> &str;
    /// Whether the gateway is configured and should be offered.
    fn enabled(&self, settings: &Settings) -> bool;
    /// Plain text shown on the unpaid invoice.
    fn instructions(&self, _settings: &Settings, _invoice: &InvoiceCtx) -> Option<String> {
        None
    }
    /// Whether to show a "pay now" button that calls `checkout`.
    fn online(&self) -> bool {
        false
    }
    /// URL of the gateway's hosted payment page for this invoice.
    async fn checkout(&self, _settings: &Settings, _invoice: &InvoiceCtx) -> Result<String> {
        bail!("{} has no online checkout", self.key())
    }
    /// Handles POST /gateways/<key>/webhook. Must authenticate the request itself.
    /// `Ok(None)` means "valid, but nothing was paid" (other event types).
    async fn webhook(&self, _settings: &Settings, _headers: &HeaderMap, _body: &[u8]) -> Result<Option<Payment>> {
        bail!("{} has no webhook", self.key())
    }
    /// Charges the invoice to the payment method the client saved (`InvoiceCtx::customer`).
    /// `Ok(Some(reference))`: paid now, with the payment's reference for `refund`. `Ok(None)`:
    /// nothing saved, or the result comes later by webhook.
    async fn charge(&self, _settings: &Settings, _invoice: &InvoiceCtx) -> Result<Option<String>> {
        Ok(None)
    }
    /// Sends a payment back in full. `Ok(false)`: this gateway cannot, the admin has to do it by hand.
    /// `invoice_id` makes a repeated call harmless.
    async fn refund(&self, _settings: &Settings, _reference: &str, _invoice_id: i64) -> Result<bool> {
        Ok(false)
    }
    /// Sends part of a payment back. `key` names this refund: a repeated call with it is harmless.
    /// `Ok(false)`: this gateway cannot, the admin has to do it by hand.
    async fn refund_part(&self, _settings: &Settings, _reference: &str, _key: &str, _cents: i64) -> Result<bool> {
        Ok(false)
    }
    /// Deletes what the gateway saved under this reference.
    async fn forget(&self, _settings: &Settings, _customer: &str) -> Result<()> {
        Ok(())
    }
}

/// Marks a text as a translation key for the i18n completeness test.
const fn key(text: &'static str) -> &'static str {
    text
}

pub struct Plugins {
    pub provisioners: Vec<Box<dyn Provisioner>>,
    pub gateways: Vec<Box<dyn Gateway>>,
}

impl Plugins {
    pub fn builtin() -> Self {
        Self {
            provisioners: vec![Box::new(Manual), Box::new(http::Http)],
            gateways: vec![Box::new(BankTransfer), Box::new(Stripe)],
        }
    }

    pub fn provisioner(&self, key: &str) -> Option<&dyn Provisioner> {
        // "http:panel" is the "panel" instance of the "http" module family.
        let family = key.split_once(':').map_or(key, |(family, _)| family);
        self.provisioners.iter().find(|p| p.key() == family).map(|p| &**p)
    }

    pub fn gateway(&self, key: &str) -> Option<&dyn Gateway> {
        self.gateways.iter().find(|g| g.key() == key).map(|g| &**g)
    }
}

/// Does nothing: the admin sets the service up by hand.
struct Manual;

#[async_trait]
impl Provisioner for Manual {
    fn key(&self) -> &str {
        "manual"
    }
    async fn apply(&self, action: Action, ctx: &ServiceCtx, _: &Settings) -> Result<Option<Value>> {
        eprintln!("manual: {action:?} service {}", ctx.service_id);
        Ok(None)
    }
}

struct BankTransfer;

#[async_trait]
impl Gateway for BankTransfer {
    fn key(&self) -> &str {
        "bank"
    }
    fn name(&self) -> &str {
        key("Bank transfer")
    }
    fn enabled(&self, s: &Settings) -> bool {
        !s["bank_details"].is_empty()
    }
    fn instructions(&self, s: &Settings, inv: &InvoiceCtx) -> Option<String> {
        let reference = crate::i18n::tf(&inv.lang, "Payment reference: {}", &[&inv.number]);
        let amount = crate::i18n::tf(&inv.lang, "Amount: {}", &[&crate::i18n::money(&inv.lang, inv.total_cents)]);
        Some(format!("{}\n{reference}\n{amount}", s["bank_details"]))
    }
}

/// Stripe Checkout: we create a Checkout Session and Stripe calls our webhook once it is paid.
struct Stripe;

#[async_trait]
impl Gateway for Stripe {
    fn key(&self) -> &str {
        "stripe"
    }
    fn name(&self) -> &str {
        key("Card / SEPA (Stripe)")
    }
    fn enabled(&self, s: &Settings) -> bool {
        !s["stripe_secret_key"].is_empty() && !s["stripe_webhook_secret"].is_empty()
    }
    fn online(&self) -> bool {
        true
    }

    async fn checkout(&self, s: &Settings, inv: &InvoiceCtx) -> Result<String> {
        let total = inv.total_cents.to_string();
        let id = inv.id.to_string();
        // Stripe keeps the payment method for later invoices; it shows the client the consent text.
        // A client we already know there keeps their one customer record.
        let mut form = vec![
            ("mode", "payment"),
            ("success_url", inv.return_url.as_str()),
            ("cancel_url", &inv.return_url),
            ("client_reference_id", &id),
            ("payment_intent_data[setup_future_usage]", "off_session"),
            ("line_items[0][quantity]", "1"),
            ("line_items[0][price_data][currency]", "eur"),
            ("line_items[0][price_data][unit_amount]", &total),
            ("line_items[0][price_data][product_data][name]", &inv.number),
        ];
        match inv.customer("stripe") {
            Some(customer) => form.push(("customer", customer)),
            None => form.extend([("customer_creation", "always"), ("customer_email", inv.email.as_str())]),
        }
        let res: Value = stripe_http()
            .post(format!("{}/v1/checkout/sessions", stripe_base(s)))
            .bearer_auth(&s["stripe_secret_key"])
            .form(&form)
            .send()
            .await?
            .json()
            .await?;
        res["url"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("stripe: {}", res["error"]["message"].as_str().unwrap_or("no checkout url")))
    }

    async fn webhook(&self, s: &Settings, headers: &HeaderMap, body: &[u8]) -> Result<Option<Payment>> {
        let sig = headers.get("stripe-signature").and_then(|v| v.to_str().ok()).unwrap_or("");
        if !signature_ok(&s["stripe_webhook_secret"], sig, body, webnoobs_module::unix_now()) {
            bail!("stripe: bad webhook signature");
        }
        stripe_payment(&serde_json::from_slice(body)?)
    }

    async fn charge(&self, s: &Settings, inv: &InvoiceCtx) -> Result<Option<String>> {
        let Some(customer) = inv.customer("stripe") else { return Ok(None) };
        let (http, base) = (stripe_http(), stripe_base(s));
        let methods: Value = http
            // Cards only: they answer at once. A bank debit stays "processing" for days, and in
            // that time the invoice would be reminded and the service suspended over money on its way.
            // shortcut: a saved bank debit is not charged by the run, that client pays by hand; give invoices a "being charged" state when that is wanted.
            .get(format!("{base}/v1/customers/{customer}/payment_methods?type=card&limit=1"))
            .bearer_auth(&s["stripe_secret_key"])
            .send()
            .await?
            .json()
            .await?;
        // An error answer (key changed, rate limit, outage) has no list either; it is not "no card saved".
        if !methods["data"].is_array() {
            bail!("Stripe did not list the payment methods: {}", methods["error"]["message"].as_str().unwrap_or("no list in the answer"));
        }
        // The client was told this invoice would be charged: no card there is a charge that failed
        // (logged, and where the run mails about failed charges, mailed), not a silent nothing.
        let Some(method) = methods["data"][0]["id"].as_str() else { bail!("no card is saved at Stripe for this client") };
        let (total, id) = (inv.total_cents.to_string(), inv.id.to_string());
        let res: Value = http
            .post(format!("{base}/v1/payment_intents"))
            .bearer_auth(&s["stripe_secret_key"])
            // Stripe answers a repeated request with the first result instead of charging twice.
            .header("Idempotency-Key", format!("webnoobs-invoice-{id}"))
            .form(&[
                ("amount", total.as_str()),
                ("currency", "eur"),
                ("customer", customer),
                ("payment_method", method),
                ("off_session", "true"),
                ("confirm", "true"),
                ("description", &inv.number),
                ("metadata[invoice_id]", &id),
            ])
            .send()
            .await?
            .json()
            .await?;
        match res["status"].as_str() {
            Some("succeeded") if res["amount_received"].as_i64() == Some(inv.total_cents) => Ok(Some(res["id"].as_str().unwrap_or_default().to_owned())),
            // Bank debits take days; the webhook reports the outcome.
            Some("processing") => Ok(None),
            _ => bail!("stripe: {}", res["error"]["message"].as_str().or(res["status"].as_str()).unwrap_or("charge failed")),
        }
    }

    async fn refund(&self, s: &Settings, reference: &str, invoice_id: i64) -> Result<bool> {
        let res: Value = stripe_http()
            .post(format!("{}/v1/refunds", stripe_base(s)))
            .bearer_auth(&s["stripe_secret_key"])
            // Stripe answers a repeated request with the first result instead of refunding twice.
            .header("Idempotency-Key", format!("webnoobs-refund-{invoice_id}"))
            .form(&[("payment_intent", reference)])
            .send()
            .await?
            .json()
            .await?;
        match res["status"].as_str() {
            // "pending": on its way; bank debits are refunded over days.
            Some("succeeded" | "pending") => Ok(true),
            _ => bail!("stripe: {}", res["error"]["message"].as_str().or(res["status"].as_str()).unwrap_or("refund failed")),
        }
    }

    async fn refund_part(&self, s: &Settings, reference: &str, key: &str, cents: i64) -> Result<bool> {
        let res: Value = reqwest::Client::new()
            .post(format!("{}/v1/refunds", stripe_base(s)))
            .bearer_auth(&s["stripe_secret_key"])
            .header("Idempotency-Key", format!("webnoobs-refund-{key}"))
            .form(&[("payment_intent", reference), ("amount", &cents.to_string())])
            .send()
            .await?
            .json()
            .await?;
        match res["status"].as_str() {
            Some("succeeded" | "pending") => Ok(true),
            _ => bail!("stripe: {}", res["error"]["message"].as_str().or(res["status"].as_str()).unwrap_or("refund failed")),
        }
    }

    async fn forget(&self, s: &Settings, customer: &str) -> Result<()> {
        let res = stripe_http()
            .delete(format!("{}/v1/customers/{customer}", stripe_base(s)))
            .bearer_auth(&s["stripe_secret_key"])
            .send()
            .await?;
        // Gone already is as good as deleted.
        if !res.status().is_success() && res.status() != reqwest::StatusCode::NOT_FOUND {
            bail!("stripe: could not delete the customer ({})", res.status());
        }
        Ok(())
    }
}

/// The billing run waits for each call: a connection Stripe accepted and never answers must not
/// hold invoices, reminders and suspensions up until somebody restarts the server.
fn stripe_http() -> reqwest::Client {
    reqwest::Client::builder().timeout(std::time::Duration::from_secs(30)).build().unwrap_or_default()
}

/// Where Stripe's API is. `STRIPE_API_BASE` (or the setting of that name, for tests) points the
/// gateway at a stand-in such as stripe/stripe-mock.
fn stripe_base(s: &Settings) -> String {
    s.get("stripe_api_base").cloned().or_else(|| std::env::var("STRIPE_API_BASE").ok()).unwrap_or_else(|| "https://api.stripe.com".into())
}

fn stripe_payment(event: &Value) -> Result<Option<Payment>> {
    let session = &event["data"]["object"];
    // A charge we started ourselves (see `charge`) carries the invoice in its metadata. Payment
    // intents of checkouts do not; those are reported by their session below.
    if event["type"] == "payment_intent.succeeded" {
        let invoice_id = session["metadata"]["invoice_id"].as_str().and_then(|s| s.parse().ok());
        return Ok(invoice_id.map(|invoice_id| Payment {
            invoice_id,
            amount_cents: session["amount_received"].as_i64().unwrap_or(0),
            customer: None,
            reference: session["id"].as_str().map(str::to_owned),
        }));
    }
    let paid = match event["type"].as_str() {
        // Cards are paid when the session completes; SEPA debits complete first and succeed days later.
        Some("checkout.session.completed") => session["payment_status"] == "paid",
        Some("checkout.session.async_payment_succeeded") => true,
        _ => false,
    };
    if !paid {
        return Ok(None);
    }
    Ok(Some(Payment {
        invoice_id: session["client_reference_id"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .context("stripe: session without invoice reference")?,
        amount_cents: session["amount_total"].as_i64().context("stripe: session without amount")?,
        // Only what was paid at once is a card we can charge again. A bank debit that succeeded
        // days later leaves no card behind: saving its customer would promise charges that fail.
        customer: session["customer"].as_str().filter(|_| event["type"] == "checkout.session.completed").map(str::to_owned),
        reference: session["payment_intent"].as_str().map(str::to_owned),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stripe_events() {
        let event = |kind: &str, status: &str| {
            serde_json::json!({"type": kind, "data": {"object": {
                "client_reference_id": "42", "amount_total": 499, "payment_status": status, "customer": "cus_1", "payment_intent": "pi_1"}}})
        };
        let paid = Some(Payment { invoice_id: 42, amount_cents: 499, customer: Some("cus_1".into()), reference: Some("pi_1".into()) });
        assert_eq!(stripe_payment(&event("checkout.session.completed", "paid")).unwrap(), paid);
        assert_eq!(stripe_payment(&event("checkout.session.completed", "unpaid")).unwrap(), None);
        let by_debit = Some(Payment { invoice_id: 42, amount_cents: 499, customer: None, reference: Some("pi_1".into()) });
        assert_eq!(stripe_payment(&event("checkout.session.async_payment_succeeded", "paid")).unwrap(), by_debit, "paid, and no card to keep");
        assert_eq!(stripe_payment(&event("charge.refunded", "paid")).unwrap(), None);
        // Our own off-session charges name the invoice; payment intents of checkouts do not.
        let intent = |metadata: Value| serde_json::json!({"type": "payment_intent.succeeded", "data": {"object": {"id": "pi_2", "amount_received": 700, "metadata": metadata}}});
        let charged = Some(Payment { invoice_id: 9, amount_cents: 700, customer: None, reference: Some("pi_2".into()) });
        assert_eq!(stripe_payment(&intent(serde_json::json!({"invoice_id": "9"}))).unwrap(), charged);
        assert_eq!(stripe_payment(&intent(serde_json::json!({}))).unwrap(), None);
    }
}
