//! Orders, invoices, payments and the recurring run. All date math happens in SQLite.

use crate::plugins::{self, Action, ServiceCtx};
use crate::settings::{self, Settings};
use crate::mail::{self, To};
use crate::i18n::{self, tf};
use crate::{logf, App};
use minijinja::context;
use anyhow::{anyhow, bail, Context, Result};
use sqlx::{SqliteConnection, SqlitePool};

const INVOICE_DAYS_BEFORE_DUE: &str = "+14 days";
const SUSPEND_DAYS_AFTER_DUE: &str = "-7 days";
const EXPIRE_UNPAID_ORDER_AFTER: &str = "-14 days";
/// Days after the due date at which the 1st and 2nd payment reminder go out. Suspension follows at 7.
const REMINDER_DAYS: [i64; 2] = [1, 5];

/// Business dates (invoice date, due dates, periods, "paid on") are in the server's time zone
/// (the `TZ` variable): an order at half past midnight belongs to the new day, and to the new
/// year. Everything else (sessions, tokens, logs) is kept in UTC.
pub async fn today(db: &SqlitePool) -> Result<String> {
    Ok(sqlx::query_scalar("SELECT date('now', 'localtime')").fetch_one(db).await?)
}

/// The billing cycles a product can have, as stored; English reads them as they are.
pub const CYCLES: [&str; 5] = ["monthly", "quarterly", "half-yearly", "yearly", "once"];

fn cycle_step(cycle: &str) -> Option<&'static str> {
    match cycle {
        "monthly" => Some("+1 month"),
        "quarterly" => Some("+3 months"),
        "half-yearly" => Some("+6 months"),
        "yearly" => Some("+1 year"),
        _ => None,
    }
}

/// Net amount contained in a gross amount, rounded half away from zero. 1190 at 19 % -> 1000;
/// a discount of -1190 -> -1000.
pub fn net_of_gross(gross_cents: i64, rate_bp: i64) -> i64 {
    let divisor = 10_000 + rate_bp;
    gross_cents.signum() * ((gross_cents.abs() * 10_000 + divisor / 2) / divisor)
}

pub struct Item<'a> {
    pub service_id: Option<i64>,
    /// Start of the billed period; `(service_id, period)` is unique, which prevents double billing.
    pub period: Option<&'a str>,
    pub description: String,
    /// What the product consists of (its description), printed under the item.
    pub details: String,
    /// Billing cycle, to work out where the billed period ends; None for one-time items.
    pub cycle: Option<&'a str>,
    pub amount_cents: i64,
}

/// Inserts an invoice with its items and queues the notification mail. Call inside a transaction.
async fn insert_invoice(
    conn: &mut SqliteConnection,
    app: &App,
    s: &Settings,
    user_id: i64,
    lang: &str,
    due_date: &str,
    items: &[Item<'_>],
) -> Result<i64> {
    insert_invoice_as(conn, app, s, user_id, lang, due_date, items, false).await
}

/// `topup`: a request to pay money in as credit. No VAT on it and no reverse charge: the VAT is
/// on the invoices the credit pays later, and the client gets the whole amount as credit.
#[allow(clippy::too_many_arguments)]
async fn insert_invoice_as(
    conn: &mut SqliteConnection,
    app: &App,
    s: &Settings,
    user_id: i64,
    lang: &str,
    due_date: &str,
    items: &[Item<'_>],
    topup: bool,
) -> Result<i64> {
    // Reverse charge: the client pays the net price of each item and owes the VAT themselves.
    let reverse_charge: bool = !topup
        && !settings::small_business(s)
        && sqlx::query_scalar("SELECT reverse_charge FROM users WHERE id = ?").bind(user_id).fetch_one(&mut *conn).await?;
    let net_rate = if reverse_charge { settings::tax_rate_bp(s) } else { 0 };
    let mut amounts: Vec<i64> = items.iter().map(|item| net_of_gross(item.amount_cents, net_rate)).collect();
    // Each item is rounded on its own; the last one takes the leftover cent so that the total is
    // the net of what the client would have paid gross (a 100 % discount stays exactly zero).
    let total = net_of_gross(items.iter().map(|i| i.amount_cents).sum(), net_rate);
    let leftover = total - amounts.iter().sum::<i64>();
    if let Some(last) = amounts.last_mut() {
        *last += leftover;
    }
    let rate = if reverse_charge || topup { 0 } else { settings::tax_rate_bp(s) };
    let id = sqlx::query(
        "INSERT INTO invoices (user_id, total_cents, tax_cents, tax_rate_bp, small_business, due_date, reverse_charge, topup, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, datetime('now', 'localtime'))",
    )
    .bind(user_id)
    .bind(total)
    .bind(total - net_of_gross(total, rate))
    .bind(rate)
    .bind(settings::small_business(s))
    .bind(due_date)
    .bind(reverse_charge)
    .bind(topup)
    .execute(&mut *conn)
    .await?
    .last_insert_rowid();
    for (item, amount) in items.iter().zip(amounts) {
        sqlx::query(
            // The period ends the day before the next one starts; NULL for one-time items.
            "INSERT INTO invoice_items (invoice_id, service_id, period, description, amount_cents, details, period_end)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, date(?3, ?7, 'floor', '-1 day'))",
        )
        .bind(id)
        .bind(item.service_id)
        .bind(item.period)
        .bind(&item.description)
        .bind(amount)
        .bind(&item.details)
        .bind(item.cycle.and_then(cycle_step))
        .execute(&mut *conn)
        .await?;
    }
    // With a direct debit mandate the mail announces the debit (the bank rules ask for that).
    // Prepaid only: an invoice for services is paid from credit and collected by nobody.
    let from_credit = settings::prepaid_only(s) && !topup;
    let sepa: Option<String> = if crate::sepa::enabled(s) && total > 0 && !from_credit {
        let mandate: Option<i64> = sqlx::query_scalar("SELECT id FROM mandates WHERE user_id = ? AND revoked_at IS NULL").bind(user_id).fetch_optional(&mut *conn).await?;
        mandate.map(crate::sepa::reference)
    } else {
        None
    };
    let saved_method: bool = sepa.is_none()
        && total > 0
        && !from_credit
        && sqlx::query_scalar("SELECT pay_customer != '' FROM users WHERE id = ?").bind(user_id).fetch_one(&mut *conn).await?;
    mail::send(
        &mut *conn,
        app,
        s,
        To::User(user_id),
        lang,
        if topup { "topup_new" } else { "invoice_new" },
        context! { id, attach_invoice => id, number => settings::invoice_number(s, id), total_cents => total, due_date, sepa, creditor_id => s["sepa_creditor_id"].trim(), saved_method, from_credit, prepaid_only => settings::prepaid_only(s) },
    )
    .await?;
    Ok(id)
}

fn describe(product: &str, label: &str) -> String {
    if label.is_empty() { product.into() } else { format!("{product} – {label}") }
}

/// The discount in percent a promo code gives right now, None if it is unknown, switched off or used up.
pub async fn promo_percent(db: &SqlitePool, code: &str) -> Result<Option<i64>> {
    Ok(sqlx::query_scalar("SELECT percent FROM promo_codes WHERE code = ? AND active AND (max_uses = 0 OR uses < max_uses)")
        .bind(code.trim())
        .fetch_optional(db)
        .await?)
}

/// One product of an order. `label` is the client's answer to the product's question (e.g. the
/// domain), or ""; `options` are ids of the product's options.
pub struct Line {
    pub product_id: i64,
    pub label: String,
    pub options: Vec<i64>,
}

/// Creates a pending service plus its first invoice. Returns the invoice id.
/// `promo` is a promo code for the first invoice, or "".
pub async fn order(app: &App, user_id: i64, product_id: i64, label: &str, today: &str, promo: &str, options: &[i64]) -> Result<i64> {
    order_lines(app, user_id, &[Line { product_id, label: label.into(), options: options.to_vec() }], today, promo, false).await
}

/// Orders several products at once: a pending service for each, one invoice for all of them.
/// `from_cart` empties the client's cart along with it. Returns the invoice id.
pub async fn order_lines(app: &App, user_id: i64, lines: &[Line], today: &str, promo: &str, from_cart: bool) -> Result<i64> {
    if lines.is_empty() {
        bail!("nothing to order");
    }
    let s = settings::load(&app.db).await?;
    let mut tx = app.tx().await?;
    // Invoice texts are written once, in the client's language.
    let lang = mail::user_lang(&mut *tx, user_id).await?;
    // Per line: service id, product name, price with options, setup fee, details, cycle.
    let mut ordered: Vec<(i64, String, i64, i64, String, String)> = vec![];
    for line in lines {
        let product_id = line.product_id;
        let (name, price, setup, details, cycle): (String, i64, i64, String, String) =
            sqlx::query_as("SELECT name, price_cents, setup_cents, description, cycle FROM products WHERE id = ? AND active")
                .bind(product_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| anyhow!("product {product_id} not orderable"))?;
        // The ticked options, as they are now: the service keeps their names and prices.
        let (mut price, mut details, mut chosen) = (price, details, vec![]);
        // Each option once, however often the caller names it.
        let options: std::collections::BTreeSet<i64> = line.options.iter().copied().collect();
        for option_id in options {
            let (option, cents): (String, i64) = sqlx::query_as("SELECT name, price_cents FROM product_options WHERE id = ? AND product_id = ? AND active")
                .bind(option_id)
                .bind(product_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| anyhow!("option {option_id} is not available for product {product_id}"))?;
            price += cents;
            details += &format!("\n+ {option}");
            chosen.push(serde_json::json!({ "name": option, "price": cents }));
        }
        // The module is copied: the service stays with the server that creates it, even when the
        // product is pointed at another one later.
        let service_id = sqlx::query("INSERT INTO services (user_id, product_id, price_cents, label, options, module) SELECT ?1, id, ?3, ?4, ?5, module FROM products WHERE id = ?2")
            .bind(user_id)
            .bind(product_id)
            .bind(price)
            .bind(&line.label)
            .bind(serde_json::Value::from(chosen).to_string())
            .execute(&mut *tx)
            .await?
            .last_insert_rowid();
        ordered.push((service_id, name, price, setup, details, cycle));
    }
    let due: String = sqlx::query_scalar("SELECT date(?, '+7 days')").bind(today).fetch_one(&mut *tx).await?;
    let mut items = vec![];
    for (line, (service_id, name, price, setup, details, cycle)) in lines.iter().zip(&ordered) {
        items.push(Item {
            service_id: Some(*service_id),
            period: Some(today),
            description: describe(name, &line.label),
            details: details.clone(),
            cycle: Some(cycle),
            amount_cents: *price,
        });
        if *setup > 0 {
            let description = tf(&lang, "Setup fee {}", &[name]);
            items.push(Item { service_id: None, period: None, description, details: String::new(), cycle: None, amount_cents: *setup });
        }
    }
    let promo = promo.trim();
    if !promo.is_empty() {
        // Counting the use and reading the discount in one statement: a code can't be overused.
        let percent: i64 = sqlx::query_scalar(
            "UPDATE promo_codes SET uses = uses + 1 WHERE code = ? AND active AND (max_uses = 0 OR uses < max_uses) RETURNING percent",
        )
        .bind(promo)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| anyhow!("promo code {promo} is not valid"))?;
        let description = tf(&lang, "Discount {} ({} %)", &[&promo.to_uppercase(), &percent.to_string()]);
        let amount_cents = -(items.iter().map(|i| i.amount_cents).sum::<i64>() * percent / 100);
        items.push(Item { service_id: None, period: None, description, details: String::new(), cycle: None, amount_cents });
    }
    let free = items.iter().map(|i| i.amount_cents).sum::<i64>() == 0;
    let invoice_id = insert_invoice(&mut tx, app, &s, user_id, &lang, &due, &items).await?;
    if from_cart {
        sqlx::query("DELETE FROM cart WHERE user_id = ?").bind(user_id).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    if free {
        // Nothing to pay (a 100 % code): no gateway takes a payment of zero, so it counts as paid.
        mark_paid(app, invoice_id, "promo", None).await?;
    } else if settings::prepaid_only(&s) {
        // Prepaid only: an order is paid from credit on the spot if the credit covers it.
        pay_from_credit(app, invoice_id, Some(user_id)).await?;
    }
    Ok(invoice_id)
}

/// An invoice the admin writes by hand, not tied to a service.
pub async fn manual_invoice(app: &App, user_id: i64, description: &str, amount_cents: i64, today: &str) -> Result<i64> {
    let s = settings::load(&app.db).await?;
    let mut tx = app.tx().await?;
    let due: String = sqlx::query_scalar("SELECT date(?, '+14 days')").bind(today).fetch_one(&mut *tx).await?;
    let item = Item { service_id: None, period: None, description: description.into(), details: String::new(), cycle: None, amount_cents };
    let lang = mail::user_lang(&mut *tx, user_id).await?;
    let id = insert_invoice(&mut tx, app, &s, user_id, &lang, &due, &[item]).await?;
    tx.commit().await?;
    Ok(id)
}

/// Most a client can pay in at once.
// shortcut: fixed at 10,000.00; make it a setting when a host asks for another limit.
pub const TOPUP_MAX_CENTS: i64 = 1_000_000;

/// The smallest top-up the host allows, or None if clients cannot top up themselves.
pub fn topup_min_cents(s: &Settings) -> Option<i64> {
    crate::parse_cents(&s["topup_min"]).filter(|min| (1..=TOPUP_MAX_CENTS).contains(min))
}

/// Prepaid: a request for payment over `amount_cents`. Paid by any payment method, it becomes
/// credit (see `mark_paid`), which pays invoices and renewals from then on.
pub async fn topup_invoice(app: &App, user_id: i64, amount_cents: i64, today: &str) -> Result<i64> {
    let s = settings::load(&app.db).await?;
    let mut tx = app.tx().await?;
    let due: String = sqlx::query_scalar("SELECT date(?, '+14 days')").bind(today).fetch_one(&mut *tx).await?;
    let lang = mail::user_lang(&mut *tx, user_id).await?;
    let item = Item { service_id: None, period: None, description: crate::i18n::tf(&lang, "Credit top-up", &[]), details: String::new(), cycle: None, amount_cents };
    let id = insert_invoice_as(&mut tx, app, &s, user_id, &lang, &due, &[item], true).await?;
    tx.commit().await?;
    Ok(id)
}

/// Runs the provisioning module, then stores the resulting status and tells the client.
/// `actor` is the admin who asked for it, None for the system.
pub async fn service_action(app: &App, service_id: i64, action: Action, actor: Option<i64>) -> Result<()> {
    act(app, service_id, action, actor, "", "").await
}

/// Runs one of the module's own actions (see `Action::Custom`) with the client's input.
pub async fn service_custom(app: &App, service_id: i64, name: &str, input: &str, actor: Option<i64>) -> Result<()> {
    act(app, service_id, Action::Custom, actor, name, input).await
}

async fn act(app: &App, service_id: i64, action: Action, actor: Option<i64>, custom_action: &str, custom_input: &str) -> Result<()> {
    let row: Option<(String, String, i64, String, String, String, String, String, String, String)> = sqlx::query_as(
        "SELECT s.status, s.module, u.id, u.email, u.name, p.name, p.config, s.data, s.label,
                (SELECT json_group_array(json_extract(value, '$.name')) FROM json_each(s.options))
         FROM services s JOIN products p ON p.id = s.product_id JOIN users u ON u.id = s.user_id
         WHERE s.id = ?",
    )
    .bind(service_id)
    .fetch_optional(&app.db)
    .await?;
    let (status, module, client_id, client_email, client_name, product, config, data, label, options) =
        row.ok_or_else(|| anyhow!("service {service_id} not found"))?;
    // The module finds the booked options next to the product's own configuration.
    let mut config: serde_json::Value = serde_json::from_str(&config).unwrap_or_default();
    if options != "[]" {
        if !config.is_object() {
            config = serde_json::json!({});
        }
        config["options"] = serde_json::from_str(&options).unwrap_or_default();
    }
    if !action.allowed_from(&status) {
        bail!("{}", i18n::trf("Service #{} is {}, so this action is not possible.", &[&service_id.to_string(), &i18n::tr(&status)]));
    }
    let ctx = ServiceCtx {
        service_id,
        module,
        client_id,
        client_email,
        client_name,
        product,
        label,
        config,
        data: serde_json::from_str(&data).unwrap_or_default(),
        custom_action: custom_action.into(),
        custom_input: custom_input.into(),
        language: i18n::current(),
    };
    let s = settings::load(&app.db).await?;
    let new_data = app
        .plugins
        .provisioner(&ctx.module)
        .ok_or_else(|| anyhow!("provisioning module '{}' is not installed", ctx.module))?
        .apply(action, &ctx, &s)
        .await
        .with_context(|| format!("{}: {action:?} service {service_id}", ctx.module))?;

    let mut tx = app.tx().await?;
    sqlx::query("UPDATE services SET status = ?, data = coalesce(?, data) WHERE id = ?")
        .bind(action.status())
        .bind(new_data.map(|d| d.to_string()))
        .bind(service_id)
        .execute(&mut *tx)
        .await?;
    // The mail template words each action itself, so it reads naturally in every language.
    let mut action_name = format!("{action:?}").to_lowercase();
    if action == Action::Custom {
        // The client did this themselves on the service page; no mail about it.
        action_name = format!("{custom_action} {custom_input}");
    } else if action == Action::Renew {
        // The "invoice paid" mail already said it.
    } else {
        let lang = mail::user_lang(&mut *tx, client_id).await?;
        let ctx = context! { product => ctx.product.as_str(), label => ctx.label.as_str(), service_id, action => action_name.as_str() };
        mail::send(&mut *tx, app, &s, To::User(client_id), &lang, "service", ctx).await?;
    }
    let line = logf("Service #{} ({}): {}", &[&service_id.to_string(), &ctx.module, &action_name]);
    crate::log(&mut *tx, actor, &line).await?;
    tx.commit().await?;
    Ok(())
}

/// What a gateway needs to know about an invoice.
pub async fn invoice_ctx(app: &App, s: &Settings, invoice_id: i64, lang: String) -> Result<plugins::InvoiceCtx> {
    let (total_cents, email, pay_gateway, pay_customer): (i64, String, String, String) = sqlx::query_as(
        "SELECT v.total_cents, u.email, u.pay_gateway, u.pay_customer FROM invoices v JOIN users u ON u.id = v.user_id WHERE v.id = ?",
    )
    .bind(invoice_id)
    .fetch_one(&app.db)
    .await?;
    Ok(plugins::InvoiceCtx {
        id: invoice_id,
        number: settings::invoice_number(s, invoice_id),
        total_cents,
        email,
        lang,
        return_url: format!("{}/invoices/{invoice_id}", app.base_url),
        pay_gateway,
        pay_customer,
    })
}

pub async fn credit_balance(db: &SqlitePool, user_id: i64) -> Result<i64> {
    Ok(sqlx::query_scalar("SELECT coalesce(sum(amount_cents), 0) FROM credits WHERE user_id = ?").bind(user_id).fetch_one(db).await?)
}

/// Pays an unpaid invoice from the client's credit if the balance covers all of it. Returns
/// whether it did. One statement checks and books, and an invoice can be booked only once, so
/// two clicks cannot spend the credit twice.
pub async fn pay_from_credit(app: &App, invoice_id: i64, actor: Option<i64>) -> Result<bool> {
    let s = settings::load(&app.db).await?;
    let booked = sqlx::query(
        "INSERT OR IGNORE INTO credits (user_id, amount_cents, note, invoice_id)
         SELECT v.user_id, -v.total_cents, ?1, v.id FROM invoices v
         WHERE v.id = ?2 AND v.status = 'unpaid' AND v.total_cents > 0 AND NOT v.topup
           AND coalesce(v.sepa_file_id, 0) <= 0 -- in a collection file: the bank takes it
           AND (SELECT coalesce(sum(amount_cents), 0) FROM credits WHERE user_id = v.user_id) >= v.total_cents",
    )
    .bind(settings::invoice_number(&s, invoice_id))
    .bind(invoice_id)
    .execute(&app.db)
    .await?;
    if booked.rows_affected() == 0 {
        return Ok(false);
    }
    // shortcut: booking and marking paid are two steps; if a gateway webhook pays the same invoice
    // in between, the credit entry stays and the admin books it back. Join them once that happens.
    mark_paid(app, invoice_id, "credit", actor).await?;
    Ok(true)
}

/// Prepaid only: credit pays the open invoices for services, oldest first, as far as it reaches.
/// In that mode nothing else pays them, so no payment can cross this one. Not the renewal of a
/// service cancelled to the end of its term: that period never starts. With the other payment
/// methods on, the client decides with "Pay with credit" instead.
pub async fn pay_open_from_credit(app: &App, user_id: Option<i64>) -> Result<()> {
    if !settings::prepaid_only(&settings::load(&app.db).await?) {
        return Ok(());
    }
    // shortcut: tries every open invoice on each call; fine up to thousands, then filter by balance in SQL.
    let waiting: Vec<i64> = sqlx::query_scalar(
        "SELECT v.id FROM invoices v WHERE (?1 IS NULL OR v.user_id = ?1) AND v.status = 'unpaid' AND NOT v.topup AND v.total_cents > 0
           AND coalesce(v.sepa_file_id, 0) = 0 -- in a file from before the mode was switched on: the bank collects it
           AND NOT EXISTS (SELECT 1 FROM invoice_items i JOIN services s ON s.id = i.service_id
                           WHERE i.invoice_id = v.id AND (s.status = 'cancelled' OR s.cancel_at_period_end AND i.period = s.next_due))
         ORDER BY v.id",
    )
    .bind(user_id)
    .fetch_all(&app.db)
    .await?;
    for open in waiting {
        // One invoice that fails must not keep the others (or the top-up that led here) from being booked.
        if let Err(e) = pay_from_credit(app, open, None).await {
            eprintln!("paying invoice {open} from credit failed: {e:#}");
        }
    }
    Ok(())
}

/// Marks an unpaid invoice paid, moves next_due forward and activates/unsuspends its services.
/// Safe to call twice (gateway webhooks retry): the second call does nothing.
pub async fn mark_paid(app: &App, invoice_id: i64, gateway: &str, actor: Option<i64>) -> Result<()> {
    let s = settings::load(&app.db).await?;
    let mut tx = app.tx().await?;
    let user_id: Option<i64> = sqlx::query_scalar(
        "UPDATE invoices SET status = 'paid', paid_at = datetime('now', 'localtime'), gateway = ?
         WHERE id = ? AND status = 'unpaid' RETURNING user_id",
    )
    .bind(gateway)
    .bind(invoice_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(user_id) = user_id else { return Ok(()) };
    // A paid top-up is credit from here on. At most once: the entry carries the invoice's id.
    sqlx::query("INSERT INTO credits (user_id, amount_cents, note, invoice_id) SELECT user_id, total_cents, ?1, id FROM invoices WHERE id = ?2 AND topup")
        .bind(logf("Top-up {}", &[&settings::invoice_number(&s, invoice_id)]))
        .bind(invoice_id)
        .execute(&mut *tx)
        .await?;
    freeze_parties(&mut tx, &s, invoice_id).await?;
    let items: Vec<(i64, String, String, String)> = sqlx::query_as(
        "SELECT s.id, i.period, p.cycle, s.status FROM invoice_items i
         JOIN services s ON s.id = i.service_id JOIN products p ON p.id = s.product_id
         WHERE i.invoice_id = ? AND i.upgrade_to IS NULL",
    )
    .bind(invoice_id)
    .fetch_all(&mut *tx)
    .await?;
    let upgrades: Vec<(i64, i64)> =
        sqlx::query_as("SELECT service_id, upgrade_to FROM invoice_items WHERE invoice_id = ? AND upgrade_to IS NOT NULL")
            .bind(invoice_id)
            .fetch_all(&mut *tx)
            .await?;
    for (service_id, period, cycle, _) in &items {
        // 'floor' keeps Jan 31 + 1 month in February instead of rolling into March.
        // A NULL step (one-time product) makes date() return NULL, which is what we want.
        sqlx::query("UPDATE services SET next_due = date(?, ?, 'floor') WHERE id = ?")
            .bind(period)
            .bind(cycle_step(cycle))
            .bind(service_id)
            .execute(&mut *tx)
            .await?;
    }
    let number = settings::invoice_number(&s, invoice_id);
    let lang = mail::user_lang(&mut *tx, user_id).await?;
    let ctx = context! { id => invoice_id, attach_invoice => invoice_id, number => number.as_str() };
    let topup: bool = sqlx::query_scalar("SELECT topup FROM invoices WHERE id = ?").bind(invoice_id).fetch_one(&mut *tx).await?;
    mail::send(&mut *tx, app, &s, To::User(user_id), &lang, if topup { "topup_paid" } else { "invoice_paid" }, ctx).await?;
    crate::log(&mut *tx, actor, &logf("Invoice {} paid ({})", &[&number, gateway])).await?;
    tx.commit().await?;

    for (service_id, _, _, status) in items {
        let action = match status.as_str() {
            "pending" => Action::Create,
            "suspended" => Action::Unsuspend,
            "active" => Action::Renew,
            _ => continue,
        };
        // The payment stands even if provisioning fails; the admin retries from the admin page.
        if let Err(e) = service_action(app, service_id, action, None).await {
            eprintln!("provisioning failed: {e:#}");
            crate::log(&app.db, None, &logf("Provisioning failed: {}", &[&format!("{e:#}")])).await?;
        }
    }
    for (service_id, product_id) in upgrades {
        if let Err(e) = apply_plan(app, service_id, product_id, None).await {
            eprintln!("plan change failed: {e:#}");
            crate::log(&app.db, None, &logf("Provisioning failed: {}", &[&format!("{e:#}")])).await?;
        }
    }
    // Prepaid only: the top-up was made to pay what is open.
    if sqlx::query_scalar("SELECT topup FROM invoices WHERE id = ?").bind(invoice_id).fetch_one(&app.db).await? {
        Box::pin(pay_open_from_credit(app, Some(user_id))).await?;
    }
    Ok(())
}

/// Moves a service to another product and tells its module. If the module refuses, nothing changes.
async fn apply_plan(app: &App, service_id: i64, product_id: i64, actor: Option<i64>) -> Result<()> {
    let old: (i64, i64) = sqlx::query_as("SELECT product_id, price_cents FROM services WHERE id = ?").bind(service_id).fetch_one(&app.db).await?;
    // The booked options move along at their prices.
    sqlx::query(
        "UPDATE services SET product_id = ?1, price_cents = (SELECT price_cents FROM products WHERE id = ?1)
            + (SELECT coalesce(sum(json_extract(value, '$.price')), 0) FROM json_each(services.options)) WHERE id = ?2",
    )
        .bind(product_id)
        .bind(service_id)
        .execute(&app.db)
        .await?;
    if let Err(e) = service_action(app, service_id, Action::Change, actor).await {
        sqlx::query("UPDATE services SET product_id = ?, price_cents = ? WHERE id = ?")
            .bind(old.0)
            .bind(old.1)
            .bind(service_id)
            .execute(&app.db)
            .await?;
        return Err(e);
    }
    Ok(())
}

/// Products a service can move to: active ones of the service's module and billing cycle.
pub async fn plan_options(db: &SqlitePool, service_id: i64) -> Result<Vec<(i64, String, i64)>> {
    Ok(sqlx::query_as(
        "SELECT n.id, n.name, n.price_cents FROM services s JOIN products p ON p.id = s.product_id
         JOIN products n ON n.module = s.module AND n.cycle = p.cycle AND n.active AND n.id != p.id
         WHERE s.id = ? AND s.status = 'active' AND s.next_due IS NOT NULL ORDER BY n.price_cents",
    )
    .bind(service_id)
    .fetch_all(db)
    .await?)
}

/// Changes a running service's plan. A cheaper or equal one applies at once (no money back for
/// the period already paid). A dearer one is billed pro rata for the rest of the paid period and
/// applies when that invoice is paid; the invoice's id is returned.
pub async fn change_plan(app: &App, service_id: i64, product_id: i64, today: &str, actor: Option<i64>) -> Result<Option<i64>> {
    let new = plan_options(&app.db, service_id).await?.into_iter().find(|(id, ..)| *id == product_id);
    let (_, new_name, new_price) = new.ok_or_else(|| anyhow!("{}", i18n::tr("This plan is not available for this service.")))?;
    // An open invoice was written for the old plan; mixing the two would bill the wrong price.
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM invoice_items i JOIN invoices v ON v.id = i.invoice_id WHERE i.service_id = ? AND v.status = 'unpaid'",
    )
    .bind(service_id)
    .fetch_one(&app.db)
    .await?;
    if open > 0 {
        bail!("{}", i18n::tr("Please pay this service's open invoice first, then change the plan."));
    }
    // Share of the paid period that is still ahead, in whole days.
    let (user_id, old_name, old_price, next_due, days_left, days_total): (i64, String, i64, String, i64, i64) = sqlx::query_as(
        "SELECT s.user_id, p.name,
                s.price_cents - (SELECT coalesce(sum(json_extract(value, '$.price')), 0) FROM json_each(s.options)), s.next_due,
                max(0, CAST(julianday(s.next_due) - julianday(?1) AS INTEGER)),
                CAST(julianday(s.next_due) - julianday(date(s.next_due, CASE p.cycle WHEN 'yearly' THEN '-1 year' WHEN 'half-yearly' THEN '-6 months' WHEN 'quarterly' THEN '-3 months' ELSE '-1 month' END)) AS INTEGER)
         FROM services s JOIN products p ON p.id = s.product_id WHERE s.id = ?2",
    )
    .bind(today)
    .bind(service_id)
    .fetch_one(&app.db)
    .await?;
    let amount_cents = (new_price - old_price) * days_left.min(days_total) / days_total.max(1);
    if amount_cents <= 0 {
        apply_plan(app, service_id, product_id, actor).await?;
        return Ok(None);
    }
    let s = settings::load(&app.db).await?;
    let mut tx = app.tx().await?;
    let lang = mail::user_lang(&mut *tx, user_id).await?;
    let details: String = sqlx::query_scalar("SELECT description FROM products WHERE id = ?").bind(product_id).fetch_one(&mut *tx).await?;
    let (due, last_day): (String, String) =
        sqlx::query_as("SELECT min(date(?1, '+7 days'), ?2), date(?2, '-1 day')").bind(today).bind(&next_due).fetch_one(&mut *tx).await?;
    let item = Item {
        service_id: Some(service_id),
        period: None,
        // The period it pays for is part of the text: the item's own period field is the
        // renewal key (one per service and date), which an upgrade must not occupy.
        description: tf(&lang, "Plan change {} → {} (pro rata, {} to {})", &[&old_name, &new_name, &i18n::date(&lang, today), &i18n::date(&lang, &last_day)]),
        details,
        cycle: None,
        amount_cents,
    };
    let invoice_id = insert_invoice(&mut tx, app, &s, user_id, &lang, &due, &[item]).await?;
    sqlx::query("UPDATE invoice_items SET upgrade_to = ? WHERE invoice_id = ?").bind(product_id).bind(invoice_id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Some(invoice_id))
}

/// Keeps seller and buyer on a closed invoice as they are now; later profile or company changes
/// must not rewrite it.
async fn freeze_parties(conn: &mut SqliteConnection, s: &Settings, invoice_id: i64) -> Result<()> {
    sqlx::query(
        "UPDATE invoices SET parties = (
            SELECT json_object('name', u.name, 'company', u.company, 'address', u.address, 'vat_id', u.vat_id,
                               'seller_name', ?1, 'seller_address', ?2, 'seller_tax_id', ?3,
                               'reference', u.buyer_reference, 'country', u.country, 'seller_country', ?5,
                               'company_phone', ?6, 'mail_from', ?7, 'admin_email', ?8, 'bank_details', ?9, 'sepa_iban', ?10)
            FROM users u WHERE u.id = invoices.user_id)
         WHERE id = ?4 AND parties = ''",
    )
    .bind(&s["company_name"])
    .bind(&s["company_address"])
    .bind(&s["tax_id"])
    .bind(invoice_id)
    .bind(&s["company_country"])
    .bind(&s["company_phone"])
    .bind(&s["mail_from"])
    .bind(&s["admin_email"])
    .bind(&s["bank_details"])
    .bind(&s["sepa_iban"])
    .execute(conn)
    .await?;
    Ok(())
}

/// Cancels an unpaid invoice and writes its cancellation document. Orders that were never paid
/// are cancelled with it.
pub async fn cancel_invoice(app: &App, invoice_id: i64, actor: Option<i64>) -> Result<()> {
    cancel(app, invoice_id, actor, "unpaid").await
}

/// Cancels a paid invoice (a client withdrew from the contract, a mistake): writes the
/// cancellation document and tells the client. The money goes back through the gateway if it
/// can do that (see `refunds_itself`); otherwise sending it back stays with the admin, as does
/// ending the services. A refunded invoice is 'cancelled' with `paid_at` still set.
pub async fn refund_invoice(app: &App, invoice_id: i64, actor: Option<i64>) -> Result<()> {
    let s = settings::load(&app.db).await?;
    // A top-up gives back credit, so the credit has to be there still.
    let spent: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM invoices v WHERE v.id = ? AND v.topup AND v.status = 'paid'
                        AND (SELECT coalesce(sum(amount_cents), 0) FROM credits WHERE user_id = v.user_id) < v.total_cents)",
    )
    .bind(invoice_id)
    .fetch_one(&app.db)
    .await?;
    if spent {
        anyhow::bail!(crate::i18n::tr("The credit from this top-up is already spent, so it cannot be refunded."));
    }
    let paid: Option<(String, String)> =
        sqlx::query_as("SELECT coalesce(gateway, ''), payment_ref FROM invoices WHERE id = ? AND status = 'paid' AND cancels IS NULL AND payment_ref != ''")
            .bind(invoice_id)
            .fetch_optional(&app.db)
            .await?;
    // The money first: if the gateway refuses, nothing has changed and the admin sees why.
    // Asking twice is harmless, the gateway knows the invoice.
    if let Some((key, reference)) = paid
        && let Some(gateway) = app.plugins.gateway(&key).filter(|g| g.enabled(&s))
        && gateway.refund(&s, &reference, invoice_id).await?
    {
        crate::log(&app.db, actor, &logf("Invoice {} refunded through {}", &[&settings::invoice_number(&s, invoice_id), &key])).await?;
    }
    cancel(app, invoice_id, actor, "paid").await
}

async fn cancel(app: &App, invoice_id: i64, actor: Option<i64>, from: &str) -> Result<()> {
    let s = settings::load(&app.db).await?;
    let mut tx = app.tx().await?;
    let user_id: Option<i64> =
        sqlx::query_scalar("UPDATE invoices SET status = 'cancelled' WHERE id = ? AND status = ? AND cancels IS NULL RETURNING user_id")
            .bind(invoice_id)
            .bind(from)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some(user_id) = user_id {
        // Money that came from the client's credit goes back there.
        sqlx::query(
            "INSERT INTO credits (user_id, amount_cents, note)
             SELECT user_id, total_cents, ?1 FROM invoices WHERE id = ?2 AND gateway = 'credit' AND ?3 = 'paid'",
        )
        .bind(logf("Refund of invoice {}", &[&settings::invoice_number(&s, invoice_id)]))
        .bind(invoice_id)
        .bind(from)
        .execute(&mut *tx)
        .await?;
        // A refunded top-up takes its credit back with it.
        sqlx::query("INSERT INTO credits (user_id, amount_cents, note) SELECT user_id, -total_cents, ?1 FROM invoices WHERE id = ?2 AND topup AND ?3 = 'paid'")
            .bind(logf("Top-up {} refunded", &[&settings::invoice_number(&s, invoice_id)]))
            .bind(invoice_id)
            .bind(from)
            .execute(&mut *tx)
            .await?;
        freeze_parties(&mut tx, &s, invoice_id).await?;
        let document = sqlx::query(
            "INSERT INTO invoices (user_id, status, total_cents, tax_cents, tax_rate_bp, small_business, due_date, cancels, parties, reverse_charge, topup, created_at)
             SELECT user_id, 'cancelled', -total_cents, -tax_cents, tax_rate_bp, small_business, date('now', 'localtime'), id, parties, reverse_charge, topup, datetime('now', 'localtime')
             FROM invoices WHERE id = ?",
        )
        .bind(invoice_id)
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
        // Without service_id: the copies are text, not a claim on the service's billing period.
        sqlx::query(
            "INSERT INTO invoice_items (invoice_id, period, period_end, description, details, amount_cents)
             SELECT ?, period, period_end, description, details, -amount_cents FROM invoice_items WHERE invoice_id = ? ORDER BY id",
        )
        .bind(document)
        .bind(invoice_id)
        .execute(&mut *tx)
        .await?;
        let lang = mail::user_lang(&mut *tx, user_id).await?;
        let ctx = context! {
            number => settings::invoice_number(&s, invoice_id),
            document,
            attach_invoice => document,
            document_number => settings::invoice_number(&s, document),
            refund => from == "paid",
        };
        let topup: bool = sqlx::query_scalar("SELECT topup FROM invoices WHERE id = ?").bind(invoice_id).fetch_one(&mut *tx).await?;
        mail::send(&mut *tx, app, &s, To::User(user_id), &lang, if topup { "topup_cancelled" } else { "invoice_cancelled" }, ctx).await?;
        // Pending services have nothing provisioned, so no module call is needed.
        sqlx::query(
            "UPDATE services SET status = 'cancelled' WHERE status = 'pending'
             AND id IN (SELECT service_id FROM invoice_items WHERE invoice_id = ?)",
        )
        .bind(invoice_id)
        .execute(&mut *tx)
        .await?;
        // An invoice nobody paid gives its billing periods back: a service that keeps running is
        // invoiced for them again by the next run. (Without this it would run unbilled for good.)
        sqlx::query("UPDATE invoice_items SET service_id = NULL WHERE invoice_id = ?1 AND period IS NOT NULL AND ?2 = 'unpaid'")
            .bind(invoice_id)
            .bind(from)
            .execute(&mut *tx)
            .await?;
        let line = if from == "paid" { logf("Invoice #{} cancelled for a refund", &[&invoice_id.to_string()]) } else { logf("Invoice #{} cancelled", &[&invoice_id.to_string()]) };
        crate::log(&mut *tx, actor, &line).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn ids(app: &App, sql: &'static str, today: &str, offset: &str) -> Result<Vec<i64>> {
    Ok(sqlx::query_scalar(sql).bind(today).bind(offset).fetch_all(&app.db).await?)
}

/// The recurring run. Every step is idempotent, so running it twice a day or missing a day is fine.
pub async fn run(app: &App, today: &str) -> Result<()> {
    let s = settings::load(&app.db).await?;

    // 0. An upgrade nobody paid for is an upgrade nobody wants: cancel its invoice once it is due.
    //    The service just stays on its plan.
    let stale = ids(
        app,
        "SELECT DISTINCT v.id FROM invoices v JOIN invoice_items i ON i.invoice_id = v.id
         WHERE i.upgrade_to IS NOT NULL AND v.status = 'unpaid' AND v.due_date < date(?1, ?2)
           AND coalesce(v.sepa_file_id, 0) = 0", // not while the bank is collecting it
        today,
        "+0 days",
    )
    .await?;
    for invoice_id in stale {
        cancel_invoice(app, invoice_id, None).await?;
    }

    // 1. Invoice upcoming renewals. Not while an upgrade is waiting for payment: the renewal's
    //    price depends on how that ends. What a client owes on the same day goes on one invoice
    //    (twenty domains ordered together renew with one invoice, not twenty).
    let due: Vec<(i64, i64, i64, String, String, String, String, String)> = sqlx::query_as(
        "SELECT s.id, s.user_id, s.price_cents, s.next_due, p.name, s.label,
                p.description || (SELECT coalesce(group_concat(char(10) || '+ ' || json_extract(value, '$.name'), ''), '') FROM json_each(s.options)),
                p.cycle
         FROM services s JOIN products p ON p.id = s.product_id
         WHERE s.status = 'active' AND NOT s.cancel_at_period_end AND s.next_due <= date(?1, ?2)
           AND NOT EXISTS (SELECT 1 FROM invoice_items i WHERE i.service_id = s.id AND i.period = s.next_due)
           AND NOT EXISTS (SELECT 1 FROM invoice_items i JOIN invoices v ON v.id = i.invoice_id
                           WHERE i.service_id = s.id AND i.upgrade_to IS NOT NULL AND v.status = 'unpaid')
         ORDER BY s.user_id, s.next_due, s.id",
    )
    .bind(today)
    .bind(INVOICE_DAYS_BEFORE_DUE)
    .fetch_all(&app.db)
    .await?;
    for together in due.chunk_by(|a, b| (a.1, &a.3) == (b.1, &b.3)) {
        let (user_id, next_due) = (together[0].1, &together[0].3);
        let lang = mail::user_lang(&app.db, user_id).await?;
        let items: Vec<Item> = together
            .iter()
            .map(|(service_id, _, price, _, name, label, details, cycle)| Item {
                service_id: Some(*service_id),
                period: Some(next_due),
                description: describe(name, label),
                details: details.clone(),
                cycle: Some(cycle),
                amount_cents: *price,
            })
            .collect();
        let mut tx = app.tx().await?;
        let invoice_id = insert_invoice(&mut tx, app, &s, user_id, &lang, next_due, &items).await?;
        tx.commit().await?;
        if items.iter().map(|i| i.amount_cents).sum::<i64>() == 0 {
            // A service the admin made free: nobody can pay zero, so it counts as paid (and is
            // not suspended for an invoice of 0.00 a week later).
            mark_paid(app, invoice_id, "free", None).await?;
        } else {
            // Renewals pay themselves while the client's credit lasts.
            pay_from_credit(app, invoice_id, None).await?;
        }
    }

    // 2. End services the client cancelled, once the paid period is over.
    let ended = ids(
        app,
        "SELECT id FROM services WHERE cancel_at_period_end AND status IN ('active', 'suspended')
         AND next_due <= date(?1, ?2)",
        today,
        "+0 days",
    )
    .await?;

    // 2b. Prepaid only: credit that came in without a top-up (booked by the team, a refund) pays
    //     what is open before anyone is suspended for it.
    pay_open_from_credit(app, None).await?;

    // 3. Suspend services whose invoice is overdue.
    let overdue_sql = "SELECT DISTINCT s.id FROM services s
         JOIN invoice_items i ON i.service_id = s.id JOIN invoices v ON v.id = i.invoice_id
         WHERE s.status = 'active' AND v.status = 'unpaid' AND v.due_date < date(?1, ?2)
           -- not while a direct debit is to collect it: that wait is ours, not the client's
           AND (v.sepa_file_id = 0 OR (v.sepa_file_id IS NULL AND NOT EXISTS
                (SELECT 1 FROM mandates m WHERE m.user_id = v.user_id AND m.revoked_at IS NULL AND (v.topup OR NOT EXISTS (SELECT 1 FROM settings WHERE key = 'prepaid_only' AND value = '1')))))";
    let overdue = ids(app, overdue_sql, today, SUSPEND_DAYS_AFTER_DUE).await?;

    // 4. Optionally terminate services that stayed suspended and unpaid. Destroys customer data,
    //    so it is off unless the admin sets terminate_days.
    let terminate_days: i64 = s["terminate_days"].trim().parse().unwrap_or(0);
    let abandoned = if terminate_days > 0 {
        ids(
            app,
            "SELECT DISTINCT s.id FROM services s
             JOIN invoice_items i ON i.service_id = s.id JOIN invoices v ON v.id = i.invoice_id
             WHERE s.status = 'suspended' AND v.status = 'unpaid' AND v.due_date < date(?1, ?2)",
            today,
            &format!("-{terminate_days} days"),
        )
        .await?
    } else {
        vec![]
    };

    let actions = ended
        .into_iter()
        .map(|id| (id, Action::Terminate))
        .chain(overdue.into_iter().map(|id| (id, Action::Suspend)))
        .chain(abandoned.into_iter().map(|id| (id, Action::Terminate)));
    for (service_id, action) in actions {
        if let Err(e) = service_action(app, service_id, action, None).await {
            eprintln!("billing run: {e:#}");
            crate::log(&app.db, None, &logf("Billing run: {}", &[&format!("{e:#}")])).await?;
        }
    }

    // 5. Drop orders that were never paid, and invoices left on services that no longer exist.
    let stale = ids(
        app,
        "SELECT DISTINCT v.id FROM invoices v JOIN invoice_items i ON i.invoice_id = v.id
         JOIN services s ON s.id = i.service_id
         WHERE v.status = 'unpaid' AND coalesce(v.sepa_file_id, 0) = 0 -- not while the bank is collecting it
           AND ((s.status = 'pending' AND v.due_date < date(?1, ?2)) OR s.status = 'cancelled')",
        today,
        EXPIRE_UNPAID_ORDER_AFTER,
    )
    .await?;
    // A top-up nobody paid goes the same way, so that it does not stay open for good.
    let unpaid_topups = ids(
        app,
        "SELECT v.id FROM invoices v WHERE v.topup AND v.status = 'unpaid' AND coalesce(v.sepa_file_id, 0) = 0 AND v.due_date < date(?1, ?2)",
        today,
        EXPIRE_UNPAID_ORDER_AFTER,
    )
    .await?;
    for invoice_id in stale.into_iter().chain(unpaid_topups) {
        cancel_invoice(app, invoice_id, None).await?;
    }

    // 5b. On the due date, charge the payment method the client saved at a gateway. Once per
    //     invoice: if it fails, the client pays by hand like everyone else.
    let chargeable: Vec<(i64, i64)> = sqlx::query_as(
        "UPDATE invoices AS v SET charge_tried = 1
         WHERE v.status = 'unpaid' AND v.total_cents > 0 AND NOT v.charge_tried AND v.due_date <= ?1
           AND (SELECT pay_customer FROM users WHERE id = v.user_id) != ''
           -- a top-up is paid by the client's own hand; prepaid only: services are paid from credit
           AND NOT v.topup AND NOT EXISTS (SELECT 1 FROM settings WHERE key = 'prepaid_only' AND value = '1')
           AND (v.sepa_file_id = 0 OR (v.sepa_file_id IS NULL AND NOT EXISTS
                (SELECT 1 FROM mandates m WHERE m.user_id = v.user_id AND m.revoked_at IS NULL AND (v.topup OR NOT EXISTS (SELECT 1 FROM settings WHERE key = 'prepaid_only' AND value = '1')))))
         RETURNING id, user_id",
    )
    .bind(today)
    .fetch_all(&app.db)
    .await?;
    for (invoice_id, user_id) in chargeable {
        let ctx = invoice_ctx(app, &s, invoice_id, mail::user_lang(&app.db, user_id).await?).await?;
        let Some(gateway) = app.plugins.gateway(&ctx.pay_gateway).filter(|g| g.enabled(&s)) else { continue };
        match gateway.charge(&s, &ctx).await {
            Ok(Some(reference)) => {
                mark_paid(app, invoice_id, &ctx.pay_gateway, None).await?;
                sqlx::query("UPDATE invoices SET payment_ref = ? WHERE id = ? AND gateway = ?")
                    .bind(reference)
                    .bind(invoice_id)
                    .bind(&ctx.pay_gateway)
                    .execute(&app.db)
                    .await?;
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("automatic payment of invoice {invoice_id}: {e:#}");
                crate::log(&app.db, None, &logf("Automatic payment of invoice {} failed: {}", &[&ctx.number, &format!("{e:#}")])).await?;
            }
        }
    }

    // 6. Payment reminders. The counter makes each one go out exactly once.
    for (sent, days) in REMINDER_DAYS.iter().enumerate() {
        let late: Vec<(i64, i64, i64)> = sqlx::query_as(
            "UPDATE invoices AS v SET reminders = reminders + 1
             WHERE status = 'unpaid' AND NOT topup AND reminders = ?1 AND due_date <= date(?2, ?3)
               AND (v.sepa_file_id = 0 OR (v.sepa_file_id IS NULL AND NOT EXISTS
                    (SELECT 1 FROM mandates m WHERE m.user_id = v.user_id AND m.revoked_at IS NULL AND (v.topup OR NOT EXISTS (SELECT 1 FROM settings WHERE key = 'prepaid_only' AND value = '1')))))
             RETURNING id, user_id, total_cents",
        )
        .bind(sent as i64)
        .bind(today)
        .bind(format!("-{days} days"))
        .fetch_all(&app.db)
        .await?;
        for (id, user_id, total) in late {
            let ctx = context! { id, attach_invoice => id, number => settings::invoice_number(&s, id), total_cents => total, last => sent > 0 };
            let lang = mail::user_lang(&app.db, user_id).await?;
            mail::send(&app.db, app, &s, To::User(user_id), &lang, "invoice_reminder", ctx).await?;
        }
    }

    // 7. Prepaid: tell clients whose credit fell below the host's mark, once. Only those who pay
    //    from credit (they had some before) and have a service it has to pay for. Back above the
    //    mark, the next fall is told again.
    if let Some(mark) = crate::parse_cents(&s["credit_low"]).filter(|mark| *mark > 0) {
        sqlx::query("UPDATE users SET credit_warned = 0 WHERE credit_warned AND (SELECT coalesce(sum(amount_cents), 0) FROM credits c WHERE c.user_id = users.id) >= ?")
            .bind(mark)
            .execute(&app.db)
            .await?;
        let low: Vec<(i64, i64)> = sqlx::query_as(
            "UPDATE users SET credit_warned = 1
             WHERE NOT credit_warned AND (SELECT coalesce(sum(amount_cents), 0) FROM credits c WHERE c.user_id = users.id) < ?1
               AND EXISTS (SELECT 1 FROM credits c WHERE c.user_id = users.id)
               AND EXISTS (SELECT 1 FROM services sv WHERE sv.user_id = users.id AND sv.status IN ('active', 'suspended') AND NOT sv.cancel_at_period_end)
             RETURNING id, (SELECT coalesce(sum(amount_cents), 0) FROM credits c WHERE c.user_id = users.id)",
        )
        .bind(mark)
        .fetch_all(&app.db)
        .await?;
        for (user_id, credit_cents) in low {
            let lang = mail::user_lang(&app.db, user_id).await?;
            mail::send(&app.db, app, &s, To::User(user_id), &lang, "credit_low", context! { credit_cents, prepaid_only => settings::prepaid_only(&s) }).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn app_with_client() -> App {
        let app = crate::test_app().await;
        sqlx::query("INSERT INTO users (email, name, password_hash) VALUES ('a@b.c', 'A', 'x')")
            .execute(&app.db).await.unwrap();
        sqlx::query("INSERT INTO products (name, price_cents, cycle, module) VALUES ('Web S', 1190, 'monthly', 'manual')")
            .execute(&app.db).await.unwrap();
        app
    }
    async fn service(app: &App) -> (String, Option<String>) {
        sqlx::query_as("SELECT status, next_due FROM services WHERE id = 1").fetch_one(&app.db).await.unwrap()
    }
    async fn count(app: &App, sql: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string())).fetch_one(&app.db).await.unwrap()
    }

    #[tokio::test]
    async fn quarterly_and_half_yearly_cycles() {
        let app = app_with_client().await;
        assert!(CYCLES.iter().all(|c| *c == "once" || cycle_step(c).is_some()));
        // The migration that rebuilt the products table switched foreign keys back on.
        assert!(sqlx::query("INSERT INTO services (user_id, product_id, price_cents) VALUES (1, 99, 1)").execute(&app.db).await.is_err());
        sqlx::query("INSERT INTO products (name, price_cents, cycle, module) VALUES ('Q', 3000, 'quarterly', 'manual'), ('H', 6000, 'half-yearly', 'manual'), ('Q+', 12000, 'quarterly', 'manual')")
            .execute(&app.db).await.unwrap();
        let quarter = order(&app, 1, 2, "", "2026-11-30", "", &[]).await.unwrap();
        let half = order(&app, 1, 3, "", "2026-08-31", "", &[]).await.unwrap();
        mark_paid(&app, quarter, "bank", None).await.unwrap();
        mark_paid(&app, half, "bank", None).await.unwrap();
        // Nov 30 + 3 months stays in February, Aug 31 + 6 months too.
        let due: Vec<(String, String)> = sqlx::query_as(
            "SELECT s.next_due, i.period_end FROM services s JOIN invoice_items i ON i.service_id = s.id ORDER BY s.id",
        ).fetch_all(&app.db).await.unwrap();
        assert_eq!(due, [("2027-02-28".into(), "2027-02-27".into()), ("2027-02-28".into(), "2027-02-27".into())]);
        // A dearer plan halfway through the quarter costs about half the difference:
        // 45 of the 92 days from Nov 28 to Feb 28, of 90.00 more.
        let upgrade = change_plan(&app, 1, 4, "2027-01-14", None).await.unwrap().unwrap();
        assert_eq!(count(&app, &format!("SELECT total_cents FROM invoices WHERE id = {upgrade}")).await, 4402);
    }

    /// Several connections on a real file, as in production: orders and payments at the same
    /// moment all go through, none fails with "database is locked".
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn simultaneous_orders_all_succeed() {
        let file = std::env::temp_dir().join(format!("webnoobs-test-{}.db", crate::random_token().unwrap()));
        let mut app = crate::test_app().await;
        app.db = crate::connect(&format!("sqlite://{}", file.display()), 5).await.unwrap();
        sqlx::query("INSERT INTO users (email, name, password_hash) VALUES ('a@b.c', 'A', 'x')").execute(&app.db).await.unwrap();
        sqlx::query("INSERT INTO products (name, price_cents, cycle, module) VALUES ('Web S', 1190, 'monthly', 'manual')").execute(&app.db).await.unwrap();
        let jobs: Vec<_> = (0..24)
            .map(|_| {
                let app = app.clone();
                tokio::spawn(async move {
                    let invoice = order(&app, 1, 1, "", "2026-01-31", "", &[]).await?;
                    mark_paid(&app, invoice, "bank", None).await
                })
            })
            .collect();
        for job in jobs {
            job.await.unwrap().unwrap();
        }
        assert_eq!(count(&app, "SELECT count(*) FROM services WHERE status = 'active'").await, 24);
        app.db.close().await;
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", file.display()));
        }
    }

    #[tokio::test]
    async fn renewals_of_one_day_share_an_invoice() {
        let app = app_with_client().await;
        sqlx::query("INSERT INTO users (email, name, password_hash) VALUES ('b@b.c', 'B', 'x')").execute(&app.db).await.unwrap();
        // Two services of client 1 and one of client 2 from the same day, one of client 1 a day later.
        for (user, day) in [(1, "2026-01-10"), (1, "2026-01-10"), (2, "2026-01-10"), (1, "2026-01-11")] {
            let invoice = order(&app, user, 1, "", day, "", &[]).await.unwrap();
            mark_paid(&app, invoice, "bank", None).await.unwrap();
        }
        run(&app, "2026-02-01").await.unwrap();
        run(&app, "2026-02-01").await.unwrap();
        let renewals: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "SELECT v.user_id, count(*), v.total_cents, v.due_date FROM invoices v JOIN invoice_items i ON i.invoice_id = v.id
             WHERE v.id > 4 GROUP BY v.id ORDER BY v.id",
        ).fetch_all(&app.db).await.unwrap();
        assert_eq!(renewals, [(1, 2, 2380, "2026-02-10".into()), (1, 1, 1190, "2026-02-11".into()), (2, 1, 1190, "2026-02-10".into())]);
        // A cancelled renewal invoice does not leave its service running unbilled: it is invoiced again.
        cancel_invoice(&app, 6, None).await.unwrap();
        run(&app, "2026-02-01").await.unwrap();
        let again = "SELECT count(*) FROM invoices v JOIN invoice_items i ON i.invoice_id = v.id WHERE v.status = 'unpaid' AND i.service_id = 4 AND i.period = '2026-02-11'";
        assert_eq!(count(&app, again).await, 1);
        // One service of the shared invoice ends: the invoice goes, the other service gets its own.
        service_action(&app, 2, Action::Terminate, None).await.unwrap();
        run(&app, "2026-02-01").await.unwrap();
        run(&app, "2026-02-01").await.unwrap();
        assert_eq!(count(&app, "SELECT status = 'cancelled' FROM invoices WHERE id = 5").await, 1);
        let alone: (i64, i64) = sqlx::query_as(
            "SELECT v.id, v.total_cents FROM invoices v JOIN invoice_items i ON i.invoice_id = v.id WHERE v.status = 'unpaid' AND i.service_id = 1",
        ).fetch_one(&app.db).await.unwrap();
        assert_eq!(alone.1, 1190);
        mark_paid(&app, alone.0, "bank", None).await.unwrap();
        assert_eq!(count(&app, "SELECT count(*) FROM services WHERE next_due = '2026-03-10' AND status = 'active'").await, 1);
        run(&app, "2026-02-01").await.unwrap();
        assert_eq!(count(&app, "SELECT count(*) FROM invoices WHERE status = 'unpaid'").await, 2, "nothing is invoiced twice");
        // A free service renews by itself instead of being suspended over an invoice of zero.
        sqlx::query("UPDATE services SET price_cents = 0 WHERE id = 1").execute(&app.db).await.unwrap();
        run(&app, "2026-03-01").await.unwrap();
        run(&app, "2026-03-20").await.unwrap();
        let free: (String, String) = sqlx::query_as("SELECT status, next_due FROM services WHERE id = 1").fetch_one(&app.db).await.unwrap();
        assert_eq!(free, ("active".into(), "2026-04-10".into()));
    }

    /// A product pointed at another server later must not send its running services there.
    #[tokio::test]
    async fn a_service_stays_with_the_module_that_created_it() {
        let app = app_with_client().await;
        let first = order(&app, 1, 1, "", "2026-01-31", "", &[]).await.unwrap();
        sqlx::query("UPDATE products SET module = 'http:web2'").execute(&app.db).await.unwrap();
        let second = order(&app, 1, 1, "", "2026-01-31", "", &[]).await.unwrap();
        let modules: Vec<String> = sqlx::query_scalar("SELECT module FROM services ORDER BY id").fetch_all(&app.db).await.unwrap();
        assert_eq!(modules, ["manual", "http:web2"]);
        mark_paid(&app, first, "bank", None).await.unwrap();
        mark_paid(&app, second, "bank", None).await.unwrap();
        let states: Vec<String> = sqlx::query_scalar("SELECT status FROM services ORDER BY id").fetch_all(&app.db).await.unwrap();
        assert_eq!(states, ["active", "pending"], "the first is created by its own module; nobody answers for http:web2 here");
        // Plans on offer are those of the service's module, not of what its product says today.
        sqlx::query("INSERT INTO products (name, price_cents, cycle, module) VALUES ('Web M', 1990, 'monthly', 'manual'), ('Web X', 2990, 'monthly', 'http:web2')")
            .execute(&app.db).await.unwrap();
        let names: Vec<String> = plan_options(&app.db, 1).await.unwrap().into_iter().map(|o| o.1).collect();
        assert_eq!(names, ["Web M"]);
    }

    #[tokio::test]
    async fn several_products_on_one_order() {
        let app = app_with_client().await;
        sqlx::query("INSERT INTO products (name, price_cents, setup_cents, cycle, module, ask) VALUES ('Domain', 1200, 500, 'yearly', 'manual', 'Domain')")
            .execute(&app.db).await.unwrap();
        sqlx::query("INSERT INTO promo_codes (code, percent) VALUES ('HALB', 50)").execute(&app.db).await.unwrap();
        sqlx::query("INSERT INTO cart (user_id, product_id) VALUES (1, 1)").execute(&app.db).await.unwrap();
        let line = |product_id, label: &str| Line { product_id, label: label.into(), options: vec![] };
        assert!(order_lines(&app, 1, &[], "2026-01-31", "", true).await.is_err());
        assert!(order_lines(&app, 1, &[line(1, ""), line(9, "")], "2026-01-31", "", true).await.is_err());
        assert_eq!(count(&app, "SELECT (SELECT count(*) FROM services) + (SELECT count(*) FROM invoices) - (SELECT count(*) FROM cart)").await, -1, "a failed order leaves nothing behind");

        let invoice = order_lines(&app, 1, &[line(1, ""), line(2, "a.de"), line(2, "b.de")], "2026-01-31", "halb", true).await.unwrap();
        let items: Vec<(String, i64)> = sqlx::query_as("SELECT description, amount_cents FROM invoice_items WHERE invoice_id = ? ORDER BY id").bind(invoice).fetch_all(&app.db).await.unwrap();
        let wanted = [("Web S", 1190), ("Domain – a.de", 1200), ("Setup fee Domain", 500), ("Domain – b.de", 1200), ("Setup fee Domain", 500), ("Discount HALB (50 %)", -2295)];
        assert_eq!(items, wanted.map(|(text, cents)| (text.to_string(), cents)));
        assert_eq!(count(&app, "SELECT total_cents FROM invoices").await, 2295);
        assert_eq!(count(&app, "SELECT count(*) FROM cart").await, 0);
        // One payment starts all three, each with its own period.
        mark_paid(&app, invoice, "bank", None).await.unwrap();
        let due: Vec<String> = sqlx::query_scalar("SELECT next_due FROM services WHERE status = 'active' ORDER BY id").fetch_all(&app.db).await.unwrap();
        assert_eq!(due, ["2026-02-28", "2027-01-31", "2027-01-31"]);
    }

    #[test]
    fn vat_is_taken_out_of_gross() {
        assert_eq!(net_of_gross(1190, 1900), 1000);
        assert_eq!(net_of_gross(499, 1900), 419);
        assert_eq!(net_of_gross(107, 700), 100);
        assert_eq!(net_of_gross(500, 0), 500);
        assert_eq!((net_of_gross(-300, 0), net_of_gross(-1190, 1900)), (-300, -1000), "discounts and cancellations");
    }

    #[tokio::test]
    async fn order_pay_renew_suspend_cycle() {
        let app = app_with_client().await;
        let first = order(&app, 1, 1, "", "2026-01-31", "", &[]).await.unwrap();
        assert_eq!(service(&app).await, ("pending".into(), None));
        assert_eq!(count(&app, "SELECT tax_cents FROM invoices WHERE id = 1").await, 190);

        mark_paid(&app, first, "bank", None).await.unwrap();
        mark_paid(&app, first, "bank", None).await.unwrap(); // retried webhook
        assert_eq!(service(&app).await, ("active".into(), Some("2026-02-28".into())));
        // invoice created, payment received, service active: exactly once each
        assert_eq!(count(&app, "SELECT count(*) FROM emails").await, 3);

        run(&app, "2026-02-13").await.unwrap(); // 15 days before due: too early
        assert_eq!(count(&app, "SELECT count(*) FROM invoices").await, 1);
        run(&app, "2026-02-14").await.unwrap();
        run(&app, "2026-02-15").await.unwrap(); // no duplicate
        assert_eq!(count(&app, "SELECT count(*) FROM invoices").await, 2);

        run(&app, "2026-03-07").await.unwrap(); // 7 days overdue: still tolerated
        assert_eq!(service(&app).await.0, "active");
        assert_eq!(count(&app, "SELECT count(*) FROM emails WHERE subject LIKE '%eminder%'").await, 2);
        run(&app, "2026-03-08").await.unwrap();
        assert_eq!(service(&app).await.0, "suspended");

        mark_paid(&app, 2, "bank", None).await.unwrap();
        assert_eq!(service(&app).await, ("active".into(), Some("2026-03-28".into())));
    }

    #[tokio::test]
    async fn direct_debit_invoices_are_not_chased() {
        let app = app_with_client().await;
        let first = order(&app, 1, 1, "", "2026-01-10", "", &[]).await.unwrap();
        mark_paid(&app, first, "bank", None).await.unwrap();
        sqlx::query("INSERT INTO mandates (user_id, iban, holder) VALUES (1, 'DE89370400440532013000', 'A')").execute(&app.db).await.unwrap();
        let chased = || async { count(&app, "SELECT coalesce(sum(reminders), 0) FROM invoices").await };

        // The renewal is weeks overdue, but collecting it is our job: no reminder, no suspension.
        run(&app, "2026-03-20").await.unwrap();
        assert_eq!((service(&app).await.0.as_str(), chased().await), ("active", 0));
        // In a collection file: still waiting.
        sqlx::query("UPDATE invoices SET sepa_file_id = 5 WHERE status = 'unpaid'").execute(&app.db).await.unwrap();
        sqlx::query("UPDATE mandates SET revoked_at = datetime('now')").execute(&app.db).await.unwrap();
        run(&app, "2026-03-20").await.unwrap();
        assert_eq!((service(&app).await.0.as_str(), chased().await), ("active", 0));
        // The debit came back: now it is an ordinary overdue invoice.
        sqlx::query("UPDATE invoices SET sepa_file_id = 0 WHERE status = 'unpaid'").execute(&app.db).await.unwrap();
        run(&app, "2026-03-20").await.unwrap();
        assert_eq!(service(&app).await.0, "suspended");
        assert!(chased().await > 0);
    }

    #[tokio::test]
    async fn cancelled_service_ends_with_its_period_and_is_not_billed() {
        let app = app_with_client().await;
        let first = order(&app, 1, 1, "", "2026-01-10", "", &[]).await.unwrap();
        mark_paid(&app, first, "bank", None).await.unwrap();
        sqlx::query("UPDATE services SET cancel_at_period_end = 1").execute(&app.db).await.unwrap();

        run(&app, "2026-02-09").await.unwrap();
        assert_eq!(service(&app).await.0, "active");
        assert_eq!(count(&app, "SELECT count(*) FROM invoices").await, 1, "no renewal invoice");
        run(&app, "2026-02-10").await.unwrap();
        assert_eq!(service(&app).await.0, "cancelled");
    }

    #[tokio::test]
    async fn a_paid_top_up_is_credit() {
        let app = app_with_client().await;
        let balance = || async { credit_balance(&app.db, 1).await.unwrap() };
        // Also for a business client abroad: the whole amount, no reverse charge on a top-up.
        sqlx::query("UPDATE users SET reverse_charge = 1").execute(&app.db).await.unwrap();
        let topup = topup_invoice(&app, 1, 5000, "2026-01-01").await.unwrap();
        assert_eq!(count(&app, "SELECT count(*) FROM invoices WHERE topup AND total_cents = 5000 AND tax_cents = 0 AND tax_rate_bp = 0 AND NOT reverse_charge").await, 1);
        sqlx::query("UPDATE users SET reverse_charge = 0").execute(&app.db).await.unwrap();
        sqlx::query("INSERT INTO credits (user_id, amount_cents, note) VALUES (1, 6000, 'gift')").execute(&app.db).await.unwrap();
        assert!(!pay_from_credit(&app, topup, None).await.unwrap(), "credit does not buy credit");
        sqlx::query("DELETE FROM credits").execute(&app.db).await.unwrap();

        mark_paid(&app, topup, "bank", None).await.unwrap();
        mark_paid(&app, topup, "bank", None).await.unwrap();
        assert_eq!(balance().await, 5000, "booked once");
        let order = order(&app, 1, 1, "", "2026-01-02", "", &[]).await.unwrap();
        assert!(pay_from_credit(&app, order, None).await.unwrap());
        assert_eq!(balance().await, 3810);

        // What is spent cannot be sent back; with the credit there again it can, and is gone then.
        assert!(refund_invoice(&app, topup, None).await.is_err());
        assert_eq!(balance().await, 3810);
        sqlx::query("INSERT INTO credits (user_id, amount_cents, note) VALUES (1, 1190, 'gift')").execute(&app.db).await.unwrap();
        refund_invoice(&app, topup, None).await.unwrap();
        assert_eq!(balance().await, 0);

        // One nobody pays is not chased, and is dropped after a while.
        let open = topup_invoice(&app, 1, 2000, "2026-03-01").await.unwrap(); // due 03-15
        run(&app, "2026-03-29").await.unwrap();
        assert_eq!(count(&app, &format!("SELECT count(*) FROM invoices WHERE id = {open} AND status = 'unpaid' AND reminders = 0")).await, 1);
        run(&app, "2026-03-30").await.unwrap();
        assert_eq!(count(&app, &format!("SELECT count(*) FROM invoices WHERE id = {open} AND status = 'cancelled'")).await, 1);
        assert_eq!(balance().await, 0);
    }

    #[tokio::test]
    async fn prepaid_only_pays_services_from_credit() {
        let app = app_with_client().await;
        let balance = || async { credit_balance(&app.db, 1).await.unwrap() };
        let status = |id: i64| { let app = app.clone(); async move { count(&app, &format!("SELECT status = 'paid' FROM invoices WHERE id = {id}")).await == 1 } };
        sqlx::query("INSERT INTO settings VALUES ('prepaid_only', '1'), ('sepa_creditor_id', 'DE98ZZZ09999999999'), ('sepa_iban', 'DE89370400440532013000')").execute(&app.db).await.unwrap();
        sqlx::query("INSERT INTO mandates (user_id, iban, holder) VALUES (1, 'DE89370400440532013000', 'Kim')").execute(&app.db).await.unwrap();
        let collectable = format!("SELECT count(*) FROM invoices v WHERE {}", crate::sepa::COLLECTABLE);

        // No credit yet: the order waits, and no direct debit collects it.
        let first = order(&app, 1, 1, "", "2026-01-01", "", &[]).await.unwrap();
        assert!(!status(first).await);
        assert_eq!(count(&app, &collectable).await, 0);
        // The top-up itself may be collected; once it is paid, it pays the order.
        let topup = topup_invoice(&app, 1, 2000, "2026-01-01").await.unwrap();
        assert_eq!(count(&app, &collectable).await, 1);
        mark_paid(&app, topup, "bank", None).await.unwrap();
        assert!(status(first).await);
        // The mails name things as they are: no debit announced for the order, a top-up is no invoice.
        let mails: Vec<(String, String)> = sqlx::query_as("SELECT subject, body FROM emails ORDER BY id").fetch_all(&app.db).await.unwrap();
        let find = |subject: &str| mails.iter().find(|m| m.0.contains(subject)).unwrap_or_else(|| panic!("{subject}: {mails:?}")).1.clone();
        assert!(find("New invoice").contains("paid from your credit") && !find("New invoice").contains("SEPA"));
        assert!(find("Your credit top-up").contains("SEPA"));
        assert!(find("Your credit was topped up").contains("/dashboard"));
        assert_eq!((service(&app).await.0.as_str(), balance().await), ("active", 810));

        // A renewal the credit does not cover stays open until the next top-up.
        run(&app, "2026-01-25").await.unwrap();
        let renewal = count(&app, "SELECT max(id) FROM invoices").await;
        assert!(!status(renewal).await);
        // The mandate is no reason to wait: nothing collects this invoice, so it is reminded and the service suspended.
        run(&app, "2026-02-10").await.unwrap();
        assert_eq!((service(&app).await.0.as_str(), count(&app, "SELECT count(*) FROM emails WHERE subject LIKE '%eminder%'").await), ("suspended", 2));
        // Credit the team books pays it with the next run.
        sqlx::query("INSERT INTO credits (user_id, amount_cents, note) VALUES (1, 1000, 'cash')").execute(&app.db).await.unwrap();
        run(&app, "2026-02-11").await.unwrap();
        assert!(status(renewal).await);
        assert_eq!((service(&app).await.0.as_str(), balance().await), ("active", 620));

        // With enough credit an order is paid on the spot.
        sqlx::query("INSERT INTO credits (user_id, amount_cents, note) VALUES (1, 2000, 'gift')").execute(&app.db).await.unwrap();
        let second = order(&app, 1, 1, "", "2026-01-27", "", &[]).await.unwrap();
        assert!(status(second).await);
        assert_eq!(balance().await, 1430);
    }

    #[tokio::test]
    async fn credit_pays_by_itself_only_where_it_should() {
        let app = app_with_client().await;
        let paid = |id: i64| { let app = app.clone(); async move { count(&app, &format!("SELECT status = 'paid' FROM invoices WHERE id = {id}")).await == 1 } };
        // With other payment methods on, a top-up pays nothing by itself: a transfer or a card
        // charge for the open invoice may be on its way.
        let first = order(&app, 1, 1, "", "2026-01-01", "", &[]).await.unwrap();
        let topup = topup_invoice(&app, 1, 2000, "2026-01-01").await.unwrap();
        mark_paid(&app, topup, "bank", None).await.unwrap();
        assert!(!paid(first).await);
        assert!(pay_from_credit(&app, first, Some(1)).await.unwrap());
        // Prepaid only: the renewal of a service cancelled to the end of its term is left alone.
        sqlx::query("INSERT INTO settings VALUES ('prepaid_only', '1')").execute(&app.db).await.unwrap();
        run(&app, "2026-01-25").await.unwrap();
        let renewal = count(&app, "SELECT max(id) FROM invoices").await;
        assert!(!paid(renewal).await, "8.10 does not cover it");
        sqlx::query("UPDATE services SET cancel_at_period_end = 1").execute(&app.db).await.unwrap();
        let more = topup_invoice(&app, 1, 1000, "2026-01-26").await.unwrap();
        mark_paid(&app, more, "bank", None).await.unwrap();
        run(&app, "2026-01-27").await.unwrap();
        assert!(!paid(renewal).await);
        assert_eq!(credit_balance(&app.db, 1).await.unwrap(), 1810);
        // Nor the invoice of a service that was terminated meanwhile: the money would buy nothing.
        sqlx::query("UPDATE services SET cancel_at_period_end = 0, status = 'cancelled'").execute(&app.db).await.unwrap();
        pay_open_from_credit(&app, None).await.unwrap();
        assert!(!paid(renewal).await);
        // Nor, by hand, one that a direct debit file is collecting.
        sqlx::query("UPDATE services SET status = 'active'").execute(&app.db).await.unwrap();
        sqlx::query("UPDATE invoices SET sepa_file_id = 5 WHERE id = ?").bind(renewal).execute(&app.db).await.unwrap();
        assert!(!pay_from_credit(&app, renewal, Some(1)).await.unwrap());
        assert_eq!(credit_balance(&app.db, 1).await.unwrap(), 1810);
    }

    #[tokio::test]
    async fn low_credit_is_told_once() {
        let app = app_with_client().await;
        let warnings = || async { count(&app, "SELECT count(*) FROM emails WHERE body LIKE '%/dashboard%'").await };
        sqlx::query("INSERT INTO settings VALUES ('credit_low', '10')").execute(&app.db).await.unwrap();
        // No credit ever, or no service: nobody is told.
        run(&app, "2026-01-01").await.unwrap();
        sqlx::query("INSERT INTO credits (user_id, amount_cents, note) VALUES (1, 2500, 'gift')").execute(&app.db).await.unwrap();
        order(&app, 1, 1, "", "2026-01-01", "", &[]).await.unwrap();
        pay_from_credit(&app, 1, Some(1)).await.unwrap();
        run(&app, "2026-01-02").await.unwrap();
        assert_eq!(warnings().await, 0, "13.10 is above the mark");
        // The renewal takes it to 1.20: one mail, not one per day.
        run(&app, "2026-01-25").await.unwrap();
        run(&app, "2026-01-26").await.unwrap();
        assert_eq!((credit_balance(&app.db, 1).await.unwrap(), warnings().await), (120, 1));
        // Topped up and fallen again: told again.
        sqlx::query("INSERT INTO credits (user_id, amount_cents, note) VALUES (1, 1500, 'gift')").execute(&app.db).await.unwrap();
        run(&app, "2026-01-27").await.unwrap();
        sqlx::query("INSERT INTO credits (user_id, amount_cents, note) VALUES (1, -1000, 'fix')").execute(&app.db).await.unwrap();
        run(&app, "2026-01-28").await.unwrap();
        assert_eq!(warnings().await, 2);
    }

    #[tokio::test]
    async fn unpaid_order_expires() {
        let app = app_with_client().await;
        order(&app, 1, 1, "", "2026-01-01", "", &[]).await.unwrap(); // due 01-08
        run(&app, "2026-01-22").await.unwrap();
        assert_eq!(service(&app).await.0, "pending");
        run(&app, "2026-01-23").await.unwrap();
        assert_eq!(service(&app).await.0, "cancelled");
        assert_eq!(count(&app, "SELECT count(*) FROM invoices WHERE status = 'cancelled' AND cancels IS NULL").await, 1);
        // The cancellation document negates the invoice, so both together come to zero.
        let (sum, tax, items): (i64, i64, i64) = sqlx::query_as(
            "SELECT sum(total_cents), sum(tax_cents), (SELECT sum(amount_cents) FROM invoice_items) FROM invoices",
        )
        .fetch_one(&app.db).await.unwrap();
        assert_eq!((sum, tax, items), (0, 0, 0));
        assert_eq!(count(&app, "SELECT count(*) FROM invoices WHERE cancels = 1 AND parties != ''").await, 1);
    }

    #[tokio::test]
    async fn suspended_service_is_terminated_only_when_configured() {
        let app = app_with_client().await;
        let first = order(&app, 1, 1, "", "2026-01-01", "", &[]).await.unwrap();
        mark_paid(&app, first, "bank", None).await.unwrap(); // next due 02-01
        run(&app, "2026-01-20").await.unwrap(); // renewal invoice
        run(&app, "2026-02-09").await.unwrap(); // suspended
        run(&app, "2026-06-01").await.unwrap();
        assert_eq!(service(&app).await.0, "suspended", "never terminated by default");

        sqlx::query("INSERT INTO settings VALUES ('terminate_days', '30')").execute(&app.db).await.unwrap();
        run(&app, "2026-06-01").await.unwrap();
        assert_eq!(service(&app).await.0, "cancelled");
        run(&app, "2026-06-02").await.unwrap();
        assert_eq!(count(&app, "SELECT count(*) FROM invoices WHERE status = 'unpaid'").await, 0);
    }
}

#[cfg(test)]
mod order_tests {
    use super::*;

    #[tokio::test]
    async fn setup_fee_is_billed_once_and_label_shows_on_invoices() {
        let app = crate::test_app().await;
        sqlx::query("INSERT INTO users (email, name, password_hash, lang) VALUES ('a@b.c', 'A', 'x', 'de')")
            .execute(&app.db).await.unwrap();
        sqlx::query(
            "INSERT INTO products (name, price_cents, setup_cents, cycle, module, ask, description)
             VALUES ('Web S', 500, 1000, 'monthly', 'manual', 'Domain', '10 GB\n1 Domain')",
        )
        .execute(&app.db).await.unwrap();

        let first = order(&app, 1, 1, "example.org", "2026-01-01", "", &[]).await.unwrap();
        let total = |id: i64| {
            let db = app.db.clone();
            async move { sqlx::query_scalar::<_, i64>("SELECT total_cents FROM invoices WHERE id = ?").bind(id).fetch_one(&db).await.unwrap() }
        };
        assert_eq!(total(first).await, 1500);
        mark_paid(&app, first, "bank", None).await.unwrap();
        run(&app, "2026-01-20").await.unwrap();
        assert_eq!(total(2).await, 500, "renewal has no setup fee");
        let description: String = sqlx::query_scalar("SELECT description FROM invoice_items WHERE invoice_id = 2")
            .fetch_one(&app.db).await.unwrap();
        assert_eq!(description, "Web S – example.org");
        let periods: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT period, period_end, details FROM invoice_items WHERE service_id = 1 ORDER BY id",
        )
        .fetch_all(&app.db).await.unwrap();
        assert_eq!(periods, [
            ("2026-01-01".into(), "2026-01-31".into(), "10 GB\n1 Domain".into()),
            ("2026-02-01".into(), "2026-02-28".into(), "10 GB\n1 Domain".into()),
        ], "each invoice says what was delivered and for which period");
        let first_items: Vec<String> = sqlx::query_scalar("SELECT description FROM invoice_items WHERE invoice_id = 1 ORDER BY id")
            .fetch_all(&app.db).await.unwrap();
        assert_eq!(first_items, ["Web S – example.org", "Einrichtungsgebühr Web S"]);
        let subject: String = sqlx::query_scalar("SELECT subject FROM emails ORDER BY id LIMIT 1").fetch_one(&app.db).await.unwrap();
        assert_eq!(subject, "Neue Rechnung RE-00001");

        // Options: the ticked ones are in the price, on every invoice and in what the module gets.
        sqlx::query("INSERT INTO product_options (product_id, name, price_cents, active) VALUES (1, 'Backup', 200, 1), (1, 'Alt', 100, 0)")
            .execute(&app.db).await.unwrap();
        assert!(order(&app, 1, 1, "x.de", "2026-03-01", "", &[2]).await.is_err(), "switched off");
        assert!(order(&app, 1, 1, "x.de", "2026-03-01", "", &[99]).await.is_err(), "not an option of this product");
        let with_backup = order(&app, 1, 1, "opt.de", "2026-03-01", "", &[1, 1]).await.unwrap();
        let (amount, details, price, options): (i64, String, i64, String) = sqlx::query_as(
            "SELECT i.amount_cents, i.details, s.price_cents, s.options FROM invoice_items i JOIN services s ON s.id = i.service_id WHERE i.invoice_id = ?",
        )
        .bind(with_backup).fetch_one(&app.db).await.unwrap();
        assert_eq!((amount, price, options.as_str()), (700, 700, r#"[{"name":"Backup","price":200}]"#));
        assert!(details.ends_with("\n+ Backup"), "{details}");
        cancel_invoice(&app, with_backup, None).await.unwrap();

        // Credit: pays an invoice only if it covers all of it, once; a refund puts it back.
        let open = manual_invoice(&app, 1, "Extra", 700, "2026-03-01").await.unwrap();
        let add = |cents: i64| sqlx::query("INSERT INTO credits (user_id, amount_cents, note) VALUES (1, ?, 'top-up')").bind(cents).execute(&app.db);
        add(699).await.unwrap();
        assert!(!pay_from_credit(&app, open, None).await.unwrap(), "one cent short");
        add(1).await.unwrap();
        assert!(pay_from_credit(&app, open, None).await.unwrap());
        assert!(!pay_from_credit(&app, open, None).await.unwrap());
        assert_eq!(credit_balance(&app.db, 1).await.unwrap(), 0);
        refund_invoice(&app, open, None).await.unwrap();
        assert_eq!(credit_balance(&app.db, 1).await.unwrap(), 700);
        add(-700).await.unwrap();

        // Reverse charge: an EU business client pays net (1500 gross at 19 % is 1261 net), no VAT.
        sqlx::query("UPDATE users SET reverse_charge = 1").execute(&app.db).await.unwrap();
        let net = order(&app, 1, 1, "example.eu", "2026-03-01", "", &[]).await.unwrap();
        let row: (i64, i64, i64, bool) = sqlx::query_as(
            "SELECT v.total_cents, v.tax_cents, (SELECT sum(amount_cents) FROM invoice_items WHERE invoice_id = v.id), v.reverse_charge
             FROM invoices v WHERE v.id = ?",
        )
        .bind(net).fetch_one(&app.db).await.unwrap();
        assert_eq!(row, (1261, 0, 1261, true));
        // With a 100 % code the rounded items (rounded one by one they would not) still add up to nothing.
        sqlx::query("INSERT INTO promo_codes (code, percent) VALUES ('ALLES', 100)").execute(&app.db).await.unwrap();
        let free = order(&app, 1, 1, "frei.eu", "2026-03-01", "alles", &[]).await.unwrap();
        let row: (i64, i64, String) = sqlx::query_as(
            "SELECT v.total_cents, (SELECT sum(amount_cents) FROM invoice_items WHERE invoice_id = v.id), v.status FROM invoices v WHERE v.id = ?",
        )
        .bind(free).fetch_one(&app.db).await.unwrap();
        assert_eq!(row, (0, 0, "paid".into()));
        sqlx::query("UPDATE users SET reverse_charge = 0").execute(&app.db).await.unwrap();
        cancel_invoice(&app, net, None).await.unwrap();

        // Small businesses (§ 19 UStG) charge no VAT, and the invoice remembers that.
        sqlx::query("INSERT INTO settings VALUES ('small_business', '1')").execute(&app.db).await.unwrap();
        let third = order(&app, 1, 1, "example.net", "2026-03-01", "", &[]).await.unwrap();
        let (tax, flag): (i64, bool) = sqlx::query_as("SELECT tax_cents, small_business FROM invoices WHERE id = ?")
            .bind(third).fetch_one(&app.db).await.unwrap();
        assert_eq!((tax, flag), (0, true));
        let (tax, flag): (i64, bool) = sqlx::query_as("SELECT tax_cents, small_business FROM invoices WHERE id = 1")
            .fetch_one(&app.db).await.unwrap();
        assert!(tax > 0 && !flag, "earlier invoices keep their VAT");

        // Plan change. Product 1 costs 500 a month; service 1 is paid until 2026-03-01 at this point.
        sqlx::query(
            "INSERT INTO products (name, price_cents, cycle, module, description) VALUES
             ('Web L', 1400, 'monthly', 'manual', '50 GB'), ('Web XS', 300, 'monthly', 'manual', ''), ('Yearly', 100, 'yearly', 'manual', '')",
        )
        .execute(&app.db).await.unwrap();
        mark_paid(&app, 2, "bank", None).await.unwrap();
        // Paying for another period tells the module (a registrar renews the domain then).
        let renewed: i64 = sqlx::query_scalar("SELECT count(*) FROM activity WHERE text LIKE '%: renew'").fetch_one(&app.db).await.unwrap();
        assert_eq!(renewed, 1);
        let state = || async {
            sqlx::query_as::<_, (i64, i64, String)>("SELECT product_id, price_cents, next_due FROM services WHERE id = 1").fetch_one(&app.db).await.unwrap()
        };
        assert_eq!(state().await, (1, 500, "2026-03-01".into()));
        let names: Vec<String> = plan_options(&app.db, 1).await.unwrap().into_iter().map(|o| o.1).collect();
        assert_eq!(names, ["Web XS", "Web L"], "same module and cycle only");
        assert!(change_plan(&app, 1, 4, "2026-02-15", None).await.is_err(), "another billing cycle");
        // Upgrade on 02-15: 14 of the period's 28 days are left, so half of the 900 difference.
        let upgrade = change_plan(&app, 1, 2, "2026-02-15", None).await.unwrap().unwrap();
        let (total, text): (i64, String) = sqlx::query_as(
            "SELECT v.total_cents, i.description FROM invoices v JOIN invoice_items i ON i.invoice_id = v.id WHERE v.id = ?",
        )
        .bind(upgrade).fetch_one(&app.db).await.unwrap();
        assert_eq!((total, text.as_str()), (450, "Tarifwechsel Web S → Web L (anteilig, 15.02.2026 bis 28.02.2026)"));
        assert_eq!(state().await.0, 1, "not before it is paid");
        assert!(change_plan(&app, 1, 3, "2026-02-15", None).await.is_err(), "one open invoice at a time");
        // While the upgrade is open no renewal is invoiced; unpaid at its due date it is dropped.
        let invoices = || async { sqlx::query_scalar::<_, i64>("SELECT count(*) FROM invoices").fetch_one(&app.db).await.unwrap() };
        let before = invoices().await;
        run(&app, "2026-02-21").await.unwrap();
        assert_eq!(invoices().await, before);
        run(&app, "2026-02-23").await.unwrap();
        let status: String = sqlx::query_scalar("SELECT status FROM invoices WHERE id = ?").bind(upgrade).fetch_one(&app.db).await.unwrap();
        assert_eq!((status.as_str(), state().await.0), ("cancelled", 1));
        // Put the renewal that this run wrote aside, then upgrade for real.
        sqlx::query("DELETE FROM invoice_items WHERE period = '2026-03-01'").execute(&app.db).await.unwrap();
        sqlx::query("UPDATE invoices SET status = 'cancelled' WHERE status = 'unpaid'").execute(&app.db).await.unwrap();
        let upgrade = change_plan(&app, 1, 2, "2026-02-15", None).await.unwrap().unwrap();
        mark_paid(&app, upgrade, "bank", None).await.unwrap();
        assert_eq!(state().await, (2, 1400, "2026-03-01".into()), "new plan, same due date");
        // Downgrade: at once, without an invoice.
        assert_eq!(change_plan(&app, 1, 3, "2026-02-20", None).await.unwrap(), None);
        assert_eq!(state().await, (3, 300, "2026-03-01".into()));

        // Promo codes: a percentage off the first invoice (price and setup fee), limited uses.
        sqlx::query("INSERT INTO promo_codes (code, percent, max_uses) VALUES ('START', 20, 1), ('FREE', 100, 0)")
            .execute(&app.db).await.unwrap();
        assert_eq!(promo_percent(&app.db, " start ").await.unwrap(), Some(20));
        let discounted = order(&app, 1, 1, "a.example", "2026-03-01", "start", &[]).await.unwrap();
        let (total, discount): (i64, String) = sqlx::query_as(
            "SELECT v.total_cents, i.description FROM invoices v JOIN invoice_items i ON i.invoice_id = v.id
             WHERE v.id = ? AND i.amount_cents < 0",
        )
        .bind(discounted).fetch_one(&app.db).await.unwrap();
        assert_eq!((total, discount.as_str()), (1200, "Rabatt START (20 %)"), "1500 minus 20 %");
        assert_eq!(promo_percent(&app.db, "START").await.unwrap(), None, "used up");
        assert!(order(&app, 1, 1, "b.example", "2026-03-01", "START", &[]).await.is_err());
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM services WHERE label = 'b.example'").fetch_one(&app.db).await.unwrap();
        assert_eq!(left, 0, "a refused order leaves nothing behind");
        let free = order(&app, 1, 1, "c.example", "2026-03-01", "FREE", &[]).await.unwrap();
        let state: (String, String) = sqlx::query_as(
            "SELECT v.status, s.status FROM invoices v JOIN services s ON s.label = 'c.example' WHERE v.id = ?",
        )
        .bind(free).fetch_one(&app.db).await.unwrap();
        assert_eq!(state, ("paid".into(), "active".into()), "nothing to pay, so it is active at once");
    }
}
