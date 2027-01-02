//! Install-wide settings, edited on /admin/settings and stored as key/value rows.

use anyhow::Result;
use sqlx::SqlitePool;
use std::collections::HashMap;

/// Every known key is present after `load`, so `settings["key"]` never panics for keys in `DEFS`.
pub type Settings = HashMap<String, String>;

#[derive(Clone, Copy, PartialEq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Text,
    Area,
    /// Never rendered back into the form; an empty submission keeps the stored value.
    Secret,
    /// "1" or "0", shown as a yes/no choice.
    YesNo,
}

#[derive(serde::Serialize)]
pub struct Def {
    pub key: &'static str,
    pub label: &'static str,
    pub default: &'static str,
    pub kind: Kind,
}

const fn def(key: &'static str, label: &'static str, default: &'static str, kind: Kind) -> Def {
    Def { key, label, default, kind }
}

// Labels are translation keys (English); the `key(...)` wrapper only marks them for the i18n test.
const fn key(text: &'static str) -> &'static str {
    text
}

pub const DEFS: &[Def] = &[
    def("company_name", key("Company name"), "webnoobs", Kind::Text),
    def("theme", key("Theme (a folder in the themes directory)"), "", Kind::Text),
    def("company_address", key("Company address (printed on invoices; postcode and city as the last line)"), "", Kind::Area),
    def("company_country", key("Country of the company as a two-letter code, e.g. DE (for e-invoices)"), "DE", Kind::Text),
    def("company_phone", key("Phone number of the company (for e-invoices)"), "", Kind::Text),
    def("tax_id", key("Tax number / VAT ID"), "", Kind::Text),
    def("small_business", key("Small business without VAT (German Kleinunternehmerregelung, § 19 UStG)"), "0", Kind::YesNo),
    def("tax_rate", key("VAT rate in % (ignored for small businesses)"), "19", Kind::Text),
    def("oss_rates", key("VAT rates for consumers in other EU countries (One-Stop-Shop), one per line: country rate, e.g. FR 20 (empty = off)"), "", Kind::Area),
    def("invoice_prefix", key("Invoice number prefix"), "RE-", Kind::Text),
    def("invoice_footer", key("Footer text on invoices"), "", Kind::Area),
    def("legal_links", key("Legal pages, one per line: label url (shown on every page; orders need consent)"), "", Kind::Area),
    def("bank_details", key("Bank details for transfers (empty = payment method off)"), "", Kind::Area),
    def("sepa_creditor_id", key("SEPA direct debit: your creditor identifier (empty = off)"), "", Kind::Text),
    def("sepa_iban", key("SEPA direct debit: IBAN of the account that collects"), "", Kind::Text),
    def("topup_min", key("Prepaid: smallest amount clients can pay in as credit themselves, e.g. 5 (empty = clients cannot top up)"), "", Kind::Text),
    def("prepaid_only", key("Prepaid only: services are paid from credit and in no other way (clients top up first)"), "0", Kind::YesNo),
    def("credit_low", key("Prepaid: warn clients by mail when their credit falls below this amount, e.g. 10 (empty = no warning)"), "", Kind::Text),
    def("terminate_days", key("Terminate suspended services after this many days overdue (0 = never)"), "0", Kind::Text),
    def("admin_email", key("Email address for notifications to the team"), "", Kind::Text),
    def("ticket_close_days", key("Close answered tickets after this many days without a reply from the client (0 = never)"), "0", Kind::Text),
    def("reply_templates", key("Ticket reply templates for the team: a title line, then the text; a line with --- between templates"), "", Kind::Area),
    def("mail_from", key("Sender, e.g. Webnoobs <billing@example.com>"), "", Kind::Text),
    def("smtp_url", key("SMTP URL, e.g. smtps://user:password@mail.example.com:465"), "", Kind::Secret),
    def("http_modules", key("HTTP modules, one per line: name url secret (product module: http:name)"), "", Kind::Area),
    def("hook_url", key("Event webhook: URL that is told what happens (empty = off)"), "", Kind::Text),
    def("hook_secret", key("Event webhook: secret that signs the calls"), "", Kind::Secret),
    def("mail_keep_days", key("Delete sent mails after this many days (0 = keep them)"), "0", Kind::Text),
    def("stripe_secret_key", key("Stripe secret key (empty = Stripe off)"), "", Kind::Secret),
    def("stripe_webhook_secret", key("Stripe webhook signing secret"), "", Kind::Secret),
];

pub async fn load(db: &SqlitePool) -> Result<Settings> {
    let mut all: Settings = DEFS.iter().map(|d| (d.key.into(), d.default.into())).collect();
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT key, value FROM settings").fetch_all(db).await?;
    all.extend(rows);
    Ok(all)
}

/// Stores the known keys present in `form`. Unknown keys are ignored.
pub async fn save(db: &SqlitePool, form: &HashMap<String, String>) -> Result<()> {
    for d in DEFS {
        let Some(mut value) = form.get(d.key).map(|v| v.trim()) else { continue };
        // An empty field keeps a stored secret, so taking one away needs its own tick.
        if d.kind == Kind::Secret && form.contains_key(&format!("clear_{}", d.key)) {
            value = "";
        } else if d.kind == Kind::Secret && value.is_empty() {
            continue;
        }
        sqlx::query("INSERT INTO settings (key, value) VALUES (?, ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value")
            .bind(d.key)
            .bind(value)
            .execute(db)
            .await?;
    }
    Ok(())
}

/// The legal pages (imprint, privacy, terms, cancellation policy) as (label, url).
pub fn legal_links(value: &str) -> Vec<(&str, &str)> {
    value.lines().filter_map(|line| line.trim().rsplit_once(char::is_whitespace)).map(|(label, url)| (label.trim(), url)).collect()
}

/// The team's ticket reply templates as (title, text).
pub fn reply_templates(value: &str) -> Vec<(String, String)> {
    let blocks = value.replace("\r\n", "\n");
    blocks
        .split("\n---\n")
        .filter_map(|block| block.trim().split_once('\n'))
        .map(|(title, text)| (title.trim().to_owned(), text.trim().to_owned()))
        .collect()
}

pub fn prepaid_only(s: &Settings) -> bool {
    s["prepaid_only"] == "1"
}

pub fn small_business(s: &Settings) -> bool {
    s["small_business"] == "1"
}

/// VAT rate in basis points: "19" -> 1900. Zero for small businesses, whatever the rate says.
/// The lines of the `oss_rates` setting as (country, rate in basis points); None if a line is not
/// "FR 20".
pub fn oss_rates(text: &str) -> Option<Vec<(String, i64)>> {
    let line = |line: &str| {
        let (country, rate) = line.split_once(char::is_whitespace)?;
        let plain = country.len() == 2 && country.bytes().all(|b| b.is_ascii_alphabetic());
        Some((country.to_ascii_uppercase(), crate::parse_cents(rate.trim()).filter(|bp| plain && *bp <= 10_000)?))
    };
    text.lines().map(str::trim).filter(|l| !l.is_empty()).map(line).collect()
}

/// The VAT rate for a client in this country: the country's own if the One-Stop-Shop rates list
/// it and it is not the company's country, else the company's rate.
pub fn tax_rate_for(s: &Settings, country: &str) -> i64 {
    let abroad = !small_business(s) && !country.eq_ignore_ascii_case(s["company_country"].trim());
    let listed = oss_rates(&s["oss_rates"]).unwrap_or_default().into_iter().find(|(c, _)| abroad && c.eq_ignore_ascii_case(country));
    listed.map_or_else(|| tax_rate_bp(s), |(_, bp)| bp)
}

pub fn tax_rate_bp(s: &Settings) -> i64 {
    if small_business(s) { 0 } else { crate::parse_cents(&s["tax_rate"]).unwrap_or(0) }
}

pub fn invoice_number(s: &Settings, id: i64) -> String {
    format!("{}{id:05}", s["invoice_prefix"])
}
