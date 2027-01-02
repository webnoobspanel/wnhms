//! The client area: dashboard, orders, invoices, services, tickets, profile.

use super::{bad, invoices, list, redirect, render, Error, Invoice, ListQuery, Page, Product, Service, Ticket, SERVICES, TICKETS};
use crate::auth::{self, User, MIN_PASSWORD_CHARS};
use crate::i18n::{self, tr, trf};
use crate::{billing, mail, settings, totp, App};
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Redirect};
use axum::routing::{get, post};
use axum::{Form, Router};
use minijinja::{context, value::Serde};
use serde::Deserialize;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/dashboard", get(dashboard))
        .route("/verify", post(verify_resend))
        .route("/order/{id}", get(order_form).post(order))
        .route("/cart", get(cart).post(cart_order))
        .route("/cart/{id}/remove", post(cart_remove))
        .route("/invoices/{id}", get(invoice))
        .route("/invoices/{id}/pdf", get(invoice_pdf))
        .route("/invoices/{id}/xml", get(invoice_xml))
        .route("/invoices/{id}/pay/{gateway}", post(pay))
        .route("/invoices/{id}/credit", post(pay_credit))
        .route("/credit/topup", post(topup))
        .route("/credit/topup/{id}/withdraw", post(topup_withdraw))
        .route("/services/{id}", get(service))
        .route("/services/{id}/cancel", post(service_cancel))
        .route("/services/{id}/password", post(service_password))
        .route("/services/{id}/plan", post(service_plan))
        .route("/services/{id}/action/{name}", post(service_custom))
        .route("/tickets", post(ticket_new))
        .route("/tickets/{id}", get(ticket).post(ticket_reply))
        .route("/tickets/{id}/file", post(ticket_file).layer(DefaultBodyLimit::max(MAX_FILE_BYTES + 64 * 1024)))
        .route("/tickets/{id}/files/{message}", get(ticket_file_get))
        .route("/profile", get(profile).post(profile_save))
        .route("/profile/password", post(password_change))
        .route("/profile/payment-method/remove", post(payment_method_remove))
        .route("/profile/email", post(email_change))
        .route("/profile/confirm", post(confirm_again))
        .route("/profile/email/keep", post(email_keep))
        .route("/profile/export", get(export))
        .route("/profile/close", post(account_close))
        .route("/profile/2fa/{step}", post(two_factor))
}

async fn dashboard(State(app): State<App>, user: User, Query(q): Query<ListQuery>) -> Page {
    let s = settings::load(&app.db).await?;
    // The three lists turn their pages together: page 2 is the next 50 of each.
    let me = Some(user.id);
    let services = list::<Service>(&app.db, SERVICES, me, &q).await?;
    let invoices = invoices(&app.db, &s, me, &q).await?;
    let tickets = list::<Ticket>(&app.db, TICKETS, me, &q).await?;
    let ctx = context! {
        // Billed, and no postal address in the profile: renewals cannot ask for it, so this page does.
        address_missing => sqlx::query_scalar::<_, bool>("SELECT trim(address) = '' AND EXISTS (SELECT 1 FROM invoices WHERE user_id = users.id) FROM users WHERE id = ?")
            .bind(user.id)
            .fetch_one(&app.db)
            .await?,
        more => context! { page => invoices.page, has_next => services.has_next || invoices.has_next || tickets.has_next, status => "", q => "" },
        services => Serde(services),
        invoices => Serde(invoices),
        tickets => Serde(tickets),
        // All of them, not only the ones on this page of the list.
        unpaid_cents => sqlx::query_scalar::<_, i64>("SELECT coalesce(sum(total_cents), 0) FROM invoices WHERE user_id = ? AND status = 'unpaid' AND NOT topup")
            .bind(user.id)
            .fetch_one(&app.db)
            .await?,
        must_verify => auth::must_verify(&app, &user).await?,
        credit_cents => billing::credit_balance(&app.db, user.id).await?,
        // The newest bookings behind that balance; all of them are in the data export.
        credits => Serde(
            sqlx::query_as::<_, (i64, String, String)>("SELECT amount_cents, note, created_at FROM credits WHERE user_id = ? ORDER BY id DESC LIMIT 20")
                .bind(user.id)
                .fetch_all(&app.db)
                .await?,
        ),
        topup_min => billing::topup_min_cents(&s),
        prepaid_only => settings::prepaid_only(&s),
        // What is new in the last two weeks is pointed out here.
        news => sqlx::query_scalar::<_, String>("SELECT title FROM news WHERE created_at > datetime('now', '-14 days') ORDER BY id DESC LIMIT 1")
            .fetch_optional(&app.db)
            .await?,
    };
    render(&app, "dashboard.html", Some(&user), ctx).await
}

async fn verify_resend(State(app): State<App>, user: User) -> Page {
    // One at a time: requests sent at the same moment would all pass the check below before one of them has written.
    let _one_at_a_time = billing::client_lock(user.id).await;
    // One link in five minutes: the address is unproven, it may be a stranger's, and every mail
    // sent here also holds up the ones other clients wait for.
    let just_sent: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM emails WHERE to_addr = ? AND body LIKE '%/verify/%' AND created_at > datetime('now', '-5 minutes'))",
    )
    .bind(&user.email)
    .fetch_one(&app.db)
    .await?;
    // With a change of address under way the link belongs to the new address: a new one to
    // this address would end the change without a word. The profile shows what is pending.
    let changing: bool = sqlx::query_scalar("SELECT pending_email != '' FROM users WHERE id = ?").bind(user.id).fetch_one(&app.db).await?;
    if changing {
        return redirect("/profile");
    }
    if !just_sent && auth::must_verify(&app, &user).await? {
        auth::send_verification(&app, user.id).await?;
    }
    redirect("/dashboard")
}

async fn orderable(app: &App, id: i64) -> Result<Product, Error> {
    sqlx::query_as("SELECT * FROM products WHERE id = ? AND active").bind(id).fetch_optional(&app.db).await?.ok_or(Error::NotFound)
}

/// The order summary with the binding "order now" button.
/// "Update total" sends the ticked options here, so the client sees the full price before ordering.
async fn order_form(State(app): State<App>, user: User, Path(product_id): Path<i64>, Query(form): Query<Order>) -> Page {
    let product = orderable(&app, product_id).await?;
    let promos: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM promo_codes WHERE active)").fetch_one(&app.db).await?;
    let options: Vec<(i64, String, i64)> =
        sqlx::query_as("SELECT id, name, price_cents FROM product_options WHERE product_id = ? AND active ORDER BY id").bind(product_id).fetch_all(&app.db).await?;
    let options: Vec<_> = options.into_iter().map(|(id, name, cents)| (id, name, cents, form.rest.contains_key(&format!("option_{id}")))).collect();
    let total = product.price_cents + product.setup_cents + options.iter().filter(|o| o.3).map(|o| o.2).sum::<i64>();
    let no_address = no_address(&app, &user).await?;
    let ctx = context! { product => Serde(product), promos, options => Serde(options), total, label => form.label, promo => form.promo, no_address, address => form.address };
    render(&app, "order.html", Some(&user), ctx).await
}

/// Whether the client has no postal address yet; the order forms ask for one then.
async fn no_address(app: &App, user: &User) -> Result<bool, Error> {
    Ok(sqlx::query_scalar("SELECT trim(address) = '' FROM users WHERE id = ?").bind(user.id).fetch_one(&app.db).await?)
}

/// Keeps the address typed into an order form in the profile, where the invoice takes it from.
/// Only while the profile has none: an address is changed in the profile, not in passing here.
async fn keep_address(app: &App, user: &User, address: &str) -> Result<(), Error> {
    let address = address.trim();
    if address.chars().count() > 500 || address.lines().count() > 8 || address.chars().any(|c| c.is_control() && c != '\n' && c != '\r') {
        return Err(bad(tr("Your address is too long or has characters that are not allowed.")));
    }
    if !address.is_empty() {
        sqlx::query("UPDATE users SET address = ? WHERE id = ? AND trim(address) = ''").bind(address).bind(user.id).execute(&app.db).await?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct Order {
    #[serde(default)]
    address: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    accept: String,
    #[serde(default)]
    promo: String,
    /// The "Add to cart" button: put it aside instead of ordering now.
    cart: Option<String>,
    /// Ticked options arrive as `option_<id>=1`.
    #[serde(flatten)]
    rest: std::collections::HashMap<String, String>,
}

/// Checks the client's answer to a product's question. Modules validate the details (e.g. domain syntax).
pub fn order_label(product: &Product, label: &str) -> Result<String, Error> {
    let label = label.trim();
    if product.ask.is_empty() {
        return Ok(String::new());
    }
    if label.is_empty() || label.len() > 253 || label.chars().any(char::is_control) {
        return Err(bad(trf("Please enter: {}", &[&product.ask])));
    }
    Ok(label.into())
}

/// At most this many products wait in one cart.
const CART_LINES: i64 = 20;

const ORDERS_PER_DAY: i64 = 20;

/// Every order mails its invoice, also to the address for invoices, which nobody has confirmed.
/// Without a limit a client could have this server send a stranger mail after mail (and use up
/// invoice numbers). Counts every invoice of the day that is not a top-up; those have their own limit.
async fn orders_today(app: &App, user: &User) -> Result<(), Error> {
    let today: i64 = sqlx::query_scalar("SELECT count(*) FROM invoices WHERE user_id = ? AND NOT topup AND cancels IS NULL AND created_at > datetime('now', 'localtime', '-1 day')")
        .bind(user.id)
        .fetch_one(&app.db)
        .await?;
    if today >= ORDERS_PER_DAY {
        return Err(bad(tr("You have placed many orders today. Please pay the open ones or try again tomorrow, or write to us.")));
    }
    Ok(())
}

async fn order(State(app): State<App>, user: User, Path(product_id): Path<i64>, Form(form): Form<Order>) -> Page {
    let _one_at_a_time = billing::client_lock(user.id).await;
    let label = order_label(&orderable(&app, product_id).await?, &form.label)?;
    if form.cart.is_some() {
        // Only options of this product that can be booked get into the cart.
        let options: Vec<i64> = form.rest.keys().filter_map(|key| key.strip_prefix("option_")?.parse().ok()).collect();
        let added = sqlx::query(
            "INSERT INTO cart (user_id, product_id, label, options)
             SELECT ?1, ?2, ?3, (SELECT json_group_array(id) FROM product_options WHERE product_id = ?2 AND active AND id IN (SELECT value FROM json_each(?4)))
             WHERE (SELECT count(*) FROM cart WHERE user_id = ?1) < ?5",
        )
        .bind(user.id)
        .bind(product_id)
        .bind(&label)
        .bind(serde_json::to_string(&options)?)
        .bind(CART_LINES)
        .execute(&app.db)
        .await?;
        if added.rows_affected() == 0 {
            return Err(bad(tr("Your cart is full. Please order what is in it first.")));
        }
        return redirect("/cart");
    }
    // With legal pages configured, an order needs the client's consent to them.
    if form.accept.is_empty() && !settings::load(&app.db).await?["legal_links"].trim().is_empty() {
        return Err(bad(tr("Please accept the terms to order.")));
    }
    if auth::must_verify(&app, &user).await? {
        return Err(bad(tr("Please confirm your email address first: open the link in the mail we sent you.")));
    }
    if !form.promo.trim().is_empty() && billing::promo_percent(&app.db, &form.promo).await?.is_none() {
        return Err(bad(tr("This promo code is not valid.")));
    }
    keep_address(&app, &user, &form.address).await?;
    let today = billing::today(&app.db).await?;
    let options: Vec<i64> = form.rest.keys().filter_map(|key| key.strip_prefix("option_")?.parse().ok()).collect();
    orders_today(&app, &user).await?;
    let invoice_id = billing::order(&app, user.id, product_id, &label, &today, &form.promo, &options).await.map_err(|e| bad(format!("{e:#}")))?;
    redirect(&format!("/invoices/{invoice_id}"))
}

/// The cart: what waits there, with the options' names and what each line costs per period.
async fn cart(State(app): State<App>, user: User) -> Page {
    let lines: Vec<(i64, String, String, String, i64, i64, String)> = sqlx::query_as(
        "SELECT c.id, p.name, c.label, p.cycle, p.setup_cents,
                p.price_cents + (SELECT coalesce(sum(o.price_cents), 0) FROM product_options o WHERE o.id IN (SELECT value FROM json_each(c.options))),
                (SELECT coalesce(group_concat(o.name, ', '), '') FROM product_options o WHERE o.id IN (SELECT value FROM json_each(c.options)))
         FROM cart c JOIN products p ON p.id = c.product_id WHERE c.user_id = ? ORDER BY c.id",
    )
    .bind(user.id)
    .fetch_all(&app.db)
    .await?;
    let total: i64 = lines.iter().map(|line| line.4 + line.5).sum();
    let promos: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM promo_codes WHERE active)").fetch_one(&app.db).await?;
    let no_address = no_address(&app, &user).await?;
    render(&app, "cart.html", Some(&user), context! { lines => Serde(lines), total, promos, no_address }).await
}

async fn cart_remove(State(app): State<App>, user: User, Path(id): Path<i64>) -> Page {
    sqlx::query("DELETE FROM cart WHERE id = ? AND user_id = ?").bind(id).bind(user.id).execute(&app.db).await?;
    redirect("/cart")
}

/// Orders everything in the cart: one invoice for all of it.
async fn cart_order(State(app): State<App>, user: User, Form(form): Form<Order>) -> Page {
    let _one_at_a_time = billing::client_lock(user.id).await;
    if form.accept.is_empty() && !settings::load(&app.db).await?["legal_links"].trim().is_empty() {
        return Err(bad(tr("Please accept the terms to order.")));
    }
    if auth::must_verify(&app, &user).await? {
        return Err(bad(tr("Please confirm your email address first: open the link in the mail we sent you.")));
    }
    if !form.promo.trim().is_empty() && billing::promo_percent(&app.db, &form.promo).await?.is_none() {
        return Err(bad(tr("This promo code is not valid.")));
    }
    keep_address(&app, &user, &form.address).await?;
    let rows: Vec<(i64, String, String)> = sqlx::query_as("SELECT product_id, label, options FROM cart WHERE user_id = ? ORDER BY id").bind(user.id).fetch_all(&app.db).await?;
    let lines: Vec<billing::Line> = rows
        .into_iter()
        .map(|(product_id, label, options)| billing::Line { product_id, label, options: serde_json::from_str(&options).unwrap_or_default() })
        .collect();
    if lines.is_empty() {
        return Err(bad(tr("Your cart is empty.")));
    }
    let today = billing::today(&app.db).await?;
    // A product that left the shop meanwhile stops the order; the client removes it and orders the rest.
    orders_today(&app, &user).await?;
    let invoice_id = billing::order_lines(&app, user.id, &lines, &today, &form.promo, true).await.map_err(|e| bad(format!("{e:#}")))?;
    redirect(&format!("/invoices/{invoice_id}"))
}

const INVOICE: &str = "SELECT v.id, v.user_id, u.email, v.status, v.total_cents, v.tax_cents, v.tax_rate_bp,
            v.small_business, v.reverse_charge, v.sepa_file_id, v.due_date, v.created_at, v.paid_at, v.gateway, v.cancels, v.partial, v.topup
     FROM invoices v JOIN users u ON u.id = v.user_id WHERE v.id = ?";

/// Any invoice, with its printed number. Does not ask who wants it.
pub async fn invoice_any(app: &App, s: &settings::Settings, id: i64) -> anyhow::Result<Option<Invoice>> {
    let invoice: Option<Invoice> = sqlx::query_as(INVOICE).bind(id).fetch_optional(&app.db).await?;
    Ok(invoice.map(|mut v| {
        v.number = settings::invoice_number(s, id);
        v
    }))
}

/// Loads an invoice the user may see: their own, or any for admins.
async fn load_invoice(app: &App, user: &User, id: i64) -> Result<Invoice, Error> {
    let s = settings::load(&app.db).await?;
    invoice_any(app, &s, id).await?.filter(|v| v.user_id == user.id || user.is_admin).ok_or(Error::NotFound)
}

#[derive(serde::Serialize)]
struct PayOption<'a> {
    key: &'a str,
    name: &'a str,
    instructions: Option<String>,
    online: bool,
}

/// What banking apps read from a QR code to fill in a transfer (EPC069-12, in Germany "GiroCode"):
/// version 002 needs no BIC, "1" says UTF-8, then payee, IBAN, amount and the reference as free text.
fn giro_code(payee: &str, iban: &str, cents: i64, reference: &str) -> String {
    let payee: String = payee.chars().filter(|c| !c.is_control()).take(70).collect();
    format!("BCD\n002\n1\nSCT\n\n{payee}\n{iban}\nEUR{}.{:02}\n\n\n{reference}", cents / 100, cents % 100)
}

#[test]
fn giro_code_has_the_fields_in_their_places() {
    assert_eq!(giro_code("Acme\nGmbH", "DE02120300000000202051", 1645, "RE-9"), "BCD\n002\n1\nSCT\n\nAcmeGmbH\nDE02120300000000202051\nEUR16.45\n\n\nRE-9");
    assert!(giro_code(&"x".repeat(99), "DE02", 5, "r").contains(&format!("\n{}\nDE02\nEUR0.05\n", "x".repeat(70))));
}

/// What an invoice document shows; the page and the PDF are both made from this.
pub async fn invoice_doc(app: &App, s: &settings::Settings, invoice: &Invoice) -> anyhow::Result<minijinja::Value> {
    let id = invoice.id;
    let items: Vec<(String, i64, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT description, amount_cents, details, period, period_end FROM invoice_items WHERE invoice_id = ? ORDER BY id",
    )
    .bind(id)
    .fetch_all(&app.db)
    .await?;
    // One line each: the PDF is built line by line, and a description with a line break in it
    // (from the API or an import) would lose its amount there.
    let items: Vec<_> = items.into_iter().map(|(text, a, b, c, d)| (text.split_whitespace().collect::<Vec<_>>().join(" "), a, b, c, d)).collect();
    // Closed invoices show seller and buyer as they were then, open ones as they are now.
    let (name, company, address, vat_id, parties): (String, String, String, String, String) = sqlx::query_as(
        "SELECT u.name, u.company, u.address, u.vat_id, v.parties FROM invoices v JOIN users u ON u.id = v.user_id WHERE v.id = ?",
    )
    .bind(id)
    .fetch_one(&app.db)
    .await?;
    let frozen: serde_json::Value = serde_json::from_str(&parties).unwrap_or_default();
    let then_or = |key: &str, now: &str| frozen[key].as_str().unwrap_or(now).to_owned();
    let buyer = (then_or("name", &name), then_or("company", &company), then_or("address", &address), then_or("vat_id", &vat_id));
    let cancelled_by: Option<i64> =
        sqlx::query_scalar("SELECT id FROM invoices WHERE cancels = ? AND partial = 0").bind(id).fetch_optional(&app.db).await?;
    // What was given back of this invoice so far, document by document.
    let transfer = asks_for_transfer(app, s, invoice).await?;
    let corrections: Vec<(i64, i64)> =
        sqlx::query_as("SELECT id, total_cents FROM invoices WHERE cancels = ? AND partial = 1 ORDER BY id").bind(id).fetch_all(&app.db).await?;
    let refs = context! {
        corrections => corrections.iter().map(|(doc, cents)| (*doc, settings::invoice_number(s, *doc), *cents)).collect::<Vec<_>>(),
        cancels => invoice.cancels.map(|n| settings::invoice_number(s, n)),
        cancelled_by,
        cancelled_by_number => cancelled_by.map(|n| settings::invoice_number(s, n)),
    };
    Ok(context! {
        net_cents => invoice.total_cents - invoice.tax_cents,
        // 1900 -> "19", 750 -> "7,5"
        tax_percent => format!("{}", invoice.tax_rate_bp as f64 / 100.0).replace('.', ","),
        // For the PDF of an open invoice: the banking app code as one line, "|" for its line breaks
        // (a visible sign, since control characters do not survive in the PDF's markup).
        giro_line => (transfer && invoice.status == "unpaid" && invoice.cancels.is_none() && invoice.total_cents > 0)
            .then(|| crate::einvoice::find_iban(&s["bank_details"]))
            .flatten()
            .map(|iban| giro_code(&s["company_name"].replace('|', "/"), &iban, invoice.total_cents, &invoice.number.replace('|', "/")).replace('\n', "|")),
        invoice => Serde(invoice),
        debit => collected(app, s, invoice).await?,
        charged => charged(app, invoice).await?,
        transfer,
        items => Serde(items),
        buyer => Serde(buyer),
        refs,
        // Only what an invoice shows; the settings map also holds secrets.
        seller => context! {
            name => then_or("seller_name", &s["company_name"]),
            address => then_or("seller_address", &s["company_address"]),
            tax_id => then_or("seller_tax_id", &s["tax_id"]),
            bank => s["bank_details"].as_str(),
            footer => s["invoice_footer"].as_str(),
        },
    })
}

/// Whether the client is to send the money for this invoice themselves. Not when a direct debit
/// or a saved payment method takes it, and not when credit pays it (prepaid only): a document
/// that prints bank details then gets the invoice paid twice.
pub(crate) async fn asks_for_transfer(app: &App, s: &settings::Settings, invoice: &Invoice) -> Result<bool, sqlx::Error> {
    let from_credit = settings::prepaid_only(s) && !invoice.topup;
    Ok(!from_credit && !being_collected(invoice) && collected(app, s, invoice).await?.is_none() && !charged(app, invoice).await?)
}

/// The mandate (reference, masked IBAN, date) an open invoice is collected with, if it is.
pub(crate) async fn collected(app: &App, s: &settings::Settings, invoice: &Invoice) -> Result<Option<(String, String, String)>, sqlx::Error> {
    match (invoice.status.as_str(), invoice.sepa_file_id) {
        // Prepaid only: no direct debit collects an invoice for services.
        // In a file already, the bank collects it whatever the mode is now.
        ("unpaid", Some(1..)) if invoice.total_cents > 0 => crate::sepa::mandate(app, s, invoice.user_id).await,
        ("unpaid", None) if invoice.total_cents > 0 && (invoice.topup || !settings::prepaid_only(s)) => {
            if cancelled_term(app, invoice.id).await? { Ok(None) } else { crate::sepa::mandate(app, s, invoice.user_id).await }
        }
        _ => Ok(None),
    }
}

/// As the debit file: the renewal of a term the client cancelled is not collected.
async fn cancelled_term(app: &App, invoice_id: i64) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM invoice_items i JOIN services sv ON sv.id = i.service_id
                        WHERE i.invoice_id = ? AND sv.cancel_at_period_end AND i.period = sv.next_due)",
    )
    .bind(invoice_id)
    .fetch_one(&app.db)
    .await
}

/// Whether the billing run will charge this open invoice to a saved payment method (its rule:
/// once, on the due date, and not what a direct debit collects).
pub(crate) async fn charged(app: &App, invoice: &Invoice) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT v.status = 'unpaid' AND v.total_cents > 0 AND NOT v.charge_tried AND u.pay_customer != ''
           AND NOT v.topup AND NOT EXISTS (SELECT 1 FROM settings WHERE key = 'prepaid_only' AND value = '1')
           -- as step 5b of the run: not after a debit came back, not for a term the client cancelled
           AND v.sepa_file_id IS NULL AND NOT EXISTS
                (SELECT 1 FROM mandates m WHERE m.user_id = v.user_id AND m.revoked_at IS NULL AND 2 = (SELECT count(*) FROM settings WHERE key IN ('sepa_creditor_id', 'sepa_iban') AND trim(value) != ''))
           AND NOT EXISTS (SELECT 1 FROM invoice_items i JOIN services sv ON sv.id = i.service_id
                           WHERE i.invoice_id = v.id AND sv.cancel_at_period_end AND i.period = sv.next_due)
         FROM invoices v JOIN users u ON u.id = v.user_id WHERE v.id = ?",
    )
    .bind(invoice.id)
    .fetch_one(&app.db)
    .await
}

/// Whether an open invoice is in a direct debit file the bank has. Paying it another way as
/// well would pay it twice, also after the mandate was revoked: the file is out.
fn being_collected(invoice: &Invoice) -> bool {
    invoice.status == "unpaid" && invoice.sepa_file_id.is_some_and(|file| file > 0)
}

async fn invoice(State(app): State<App>, user: User, Path(id): Path<i64>) -> Page {
    let s = settings::load(&app.db).await?;
    let invoice = load_invoice(&app, &user, id).await?;
    let doc = invoice_doc(&app, &s, &invoice).await?;
    let ictx = billing::invoice_ctx(&app, &s, invoice.id, i18n::current()).await?;
    // An invoice that is collected by direct debit offers no other way to pay, or it gets paid twice.
    // Prepaid only: an invoice for services is paid from credit; money comes in through top-ups.
    let prepaid_only = settings::prepaid_only(&s) && !invoice.topup;
    let debit = collected(&app, &s, &invoice).await?;
    // A top-up the debit has not picked up yet can be paid another way: the debit comes two weeks
    // later at the earliest, too late for a client whose service waits for the credit.
    let debit_waits = invoice.topup && invoice.sepa_file_id.is_none();
    // In a file the bank has: it is collected even if the mandate was revoked since.
    let in_file = being_collected(&invoice);
    let gateways: Vec<PayOption> = if invoice.status == "unpaid" && (debit.is_none() || debit_waits) && !prepaid_only && !in_file {
        app.plugins
            .gateways
            .iter()
            // While a debit waits for this top-up: only ways we hear of at once. A bank transfer
            // is booked days later, and the debit file made in between would take the money again.
            .filter(|g| g.enabled(&s) && (debit.is_none() || g.online()))
            .map(|g| PayOption { key: g.key(), name: g.name(), instructions: g.instructions(&s, &ictx), online: g.online() })
            .collect()
    } else {
        vec![]
    };
    // Only with a bank transfer on offer and an IBAN we can read out of the bank details.
    let giro = gateways
        .iter()
        .find(|g| g.key == "bank" && invoice.total_cents > 0)
        .and_then(|_| crate::einvoice::find_iban(&s["bank_details"]))
        .and_then(|iban| totp::qr_svg(&giro_code(&s["company_name"], &iban, invoice.total_cents, &ictx.number)).ok());
    let ctx = context! {
        giro,
        in_file,
        credit_cents => if debit.is_some() || in_file { 0 } else { billing::credit_balance(&app.db, invoice.user_id).await? },
        // Whether cancelling this paid invoice sends the money back by itself.
        payment_ref => sqlx::query_scalar::<_, bool>("SELECT payment_ref != '' FROM invoices WHERE id = ?").bind(id).fetch_one(&app.db).await?,
        // None = the e-invoice can be made; else what the admin has to fill in first.
        e_invoice_missing => crate::einvoice::xml(&app, &s, &invoice, i18n::current()).await?.err().map(|missing| e_invoice_missing(&missing)),
        debit => Serde(debit),
        // Direct debit is offered: the page says so to a client who has given no mandate yet.
        // No "give a mandate" either for an invoice no mandate would collect.
        debit_on => crate::sepa::enabled(&s) && !cancelled_term(&app, invoice.id).await?,
        gateways => Serde(gateways),
        prepaid_only,
        can_top_up => billing::topup_min_cents(&s).is_some(),
        ..doc
    };
    render(&app, "invoice.html", Some(&user), ctx).await
}

async fn invoice_pdf(State(app): State<App>, user: User, Path(id): Path<i64>) -> Page {
    let s = settings::load(&app.db).await?;
    let invoice = load_invoice(&app, &user, id).await?;
    let (name, file) = crate::pdf::invoice(&app, &s, &invoice, i18n::current()).await?;
    let headers = [(header::CONTENT_TYPE, "application/pdf".to_owned()), (header::CONTENT_DISPOSITION, format!("inline; filename=\"{name}\""))];
    Ok((headers, file).into_response())
}

/// The invoice as an e-invoice (XRechnung).
async fn invoice_xml(State(app): State<App>, user: User, Path(id): Path<i64>) -> Page {
    let s = settings::load(&app.db).await?;
    // A top-up is no invoice, so there is no e-invoice of it.
    let invoice = Some(load_invoice(&app, &user, id).await?).filter(|v| !v.topup).ok_or(Error::NotFound)?;
    let (name, file) = crate::einvoice::xml(&app, &s, &invoice, i18n::current()).await?.map_err(|missing| bad(e_invoice_missing(&missing)))?;
    let headers = [(header::CONTENT_TYPE, "application/xml".to_owned()), (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")), (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned())];
    Ok((headers, file).into_response())
}

fn e_invoice_missing(missing: &[String]) -> String {
    crate::i18n::trf("An e-invoice needs details that are missing: {}.", &[&missing.join("; ")])
}

async fn pay_credit(State(app): State<App>, user: User, Path(id): Path<i64>) -> Page {
    // Collected by the bank, or paid already (a second click): the page shows which.
    let invoice = load_invoice(&app, &user, id).await?;
    if being_collected(&invoice) || invoice.status != "unpaid" {
        return redirect(&format!("/invoices/{id}"));
    }
    let (task_app, user_id) = (app.clone(), user.id);
    if !billing::finish(async move { billing::pay_from_credit(&task_app, id, Some(user_id)).await }).await? {
        return Err(bad(tr("The credit does not cover this invoice.")));
    }
    redirect(&format!("/invoices/{id}"))
}

#[derive(Deserialize)]
struct Topup {
    amount: String,
}

const TOPUPS_PER_DAY: i64 = 5;

/// Prepaid: the client asks to pay money in. They get a request for payment over the amount,
/// with every payment method an invoice has; once it is paid, the amount is their credit.
async fn topup(State(app): State<App>, user: User, Form(form): Form<Topup>) -> Page {
    let _one_at_a_time = billing::client_lock(user.id).await;
    let s = settings::load(&app.db).await?;
    let min = billing::topup_min_cents(&s).ok_or(Error::NotFound)?;
    if auth::must_verify(&app, &user).await? {
        return Err(bad(tr("Please confirm your email address first: open the link in the mail we sent you.")));
    }
    let lang = i18n::current();
    let amount = crate::parse_cents(&form.amount).filter(|cents| (min..=billing::TOPUP_MAX_CENTS).contains(cents)).ok_or_else(|| {
        bad(trf("Please enter an amount between {} and {}.", &[&i18n::money(&lang, min), &i18n::money(&lang, billing::TOPUP_MAX_CENTS)]))
    })?;
    // One open request at a time: nobody needs a stack of them, and each one sends a mail.
    let open: Option<(i64, i64)> = sqlx::query_as("SELECT v.id, (SELECT sum(amount_cents) FROM invoice_items WHERE invoice_id = v.id) FROM invoices v WHERE v.user_id = ? AND v.topup AND v.status = 'unpaid' AND coalesce(v.sepa_file_id, 0) = 0")
        .bind(user.id)
        .fetch_optional(&app.db)
        .await?;
    // Another amount than the open request: opening that one without a word reads as if the new amount had been taken.
    if open.is_some_and(|(_, cents)| cents != amount) {
        return Err(bad(tr("You already have an open top-up request over another amount. Pay that one, or withdraw it on its invoice page and ask again.")));
    }
    let open = open.map(|(id, _)| id);
    // Withdrawn ones count: asking and withdrawing in a loop would send mails (also to the second
    // invoice address, which nobody confirmed) and use up document numbers without end.
    let today: i64 = sqlx::query_scalar("SELECT count(*) FROM invoices WHERE user_id = ? AND topup AND cancels IS NULL AND created_at > datetime('now', 'localtime', '-1 day')")
        .bind(user.id)
        .fetch_one(&app.db)
        .await?;
    if open.is_none() && today >= TOPUPS_PER_DAY {
        return Err(bad(tr("You have asked for several top-ups today. Please try again tomorrow, or write to us.")));
    }
    let id = match open {
        Some(id) => id,
        None => billing::topup_invoice(&app, user.id, amount, &billing::today(&app.db).await?).await?,
    };
    redirect(&format!("/invoices/{id}"))
}

/// The client takes an unpaid top-up back (a wrong amount, a change of mind).
async fn topup_withdraw(State(app): State<App>, user: User, Path(id): Path<i64>) -> Page {
    let invoice = load_invoice(&app, &user, id).await?;
    // Not one a direct debit is collecting: the bank has it.
    if invoice.user_id != user.id || !invoice.topup || invoice.status != "unpaid" || invoice.sepa_file_id.unwrap_or(0) > 0 {
        return Err(Error::NotFound);
    }
    billing::cancel_invoice(&app, id, Some(user.id)).await?;
    redirect("/dashboard")
}

/// Sends the client to the gateway's hosted payment page.
async fn pay(State(app): State<App>, user: User, Path((id, key)): Path<(i64, String)>) -> Page {
    let s = settings::load(&app.db).await?;
    let invoice = load_invoice(&app, &user, id).await?;
    if invoice.status != "unpaid" || being_collected(&invoice) {
        return redirect(&format!("/invoices/{id}"));
    }
    if settings::prepaid_only(&s) && !invoice.topup {
        return Err(Error::NotFound);
    }
    let gateway = app.plugins.gateway(&key).filter(|g| g.enabled(&s) && g.online()).ok_or(Error::NotFound)?;
    // The gateway refusing (an amount below its minimum, a key that changed, an outage) is no
    // fault of ours to report as "internal error": say it, and keep the reason for the team.
    let url = match gateway.checkout(&s, &billing::invoice_ctx(&app, &s, invoice.id, i18n::current()).await?).await {
        Ok(url) => url,
        Err(e) => {
            crate::log(&app.db, Some(user.id), &crate::logf("Checkout for invoice {} failed: {}", &[&settings::invoice_number(&s, invoice.id), &format!("{e:#}")])).await?;
            return Err(bad(tr("Paying online did not work just now. Please try again later or pay another way.")));
        }
    };
    Ok(Redirect::to(&url).into_response())
}

async fn load_service(app: &App, user: &User, id: i64) -> Result<Service, Error> {
    sqlx::query_as(
        "SELECT s.id, s.user_id, p.name AS product, u.email, s.status, s.next_due, s.price_cents,
                p.cycle, s.cancel_at_period_end, s.data, s.label
         FROM services s JOIN products p ON p.id = s.product_id JOIN users u ON u.id = s.user_id
         WHERE s.id = ?",
    )
    .bind(id)
    .fetch_optional(&app.db)
    .await?
    .filter(|s: &Service| s.user_id == user.id || user.is_admin)
    .ok_or(Error::NotFound)
}

async fn service(State(app): State<App>, user: User, Path(id): Path<i64>) -> Page {
    let service = load_service(&app, &user, id).await?;
    // Module data is a JSON object; show it as a key/value list.
    let stored = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&service.data).unwrap_or_default();
    // Keys starting with "_" are for us, not for display: "_actions" lists what the module lets the client do.
    let actions: Vec<(&str, &str, &str)> = module_actions(&stored).collect();
    let data: Vec<(String, String)> = stored
        .iter()
        .filter(|(k, _)| !k.starts_with('_'))
        .map(|(k, v)| (k.clone(), v.as_str().map_or_else(|| v.to_string(), str::to_owned)))
        .collect();
    // Only modules that hand out a password can issue a new one.
    let has_password = data.iter().any(|(key, _)| key == "Password");
    let plans = billing::plan_options(&app.db, id).await?;
    let options: String =
        sqlx::query_scalar("SELECT coalesce(group_concat(json_extract(value, '$.name'), ', '), '') FROM services s, json_each(s.options) WHERE s.id = ?").bind(id).fetch_one(&app.db).await?;
    let price_plain = format!("{}.{:02}", service.price_cents / 100, service.price_cents % 100);
    // For the admin: which module (server) looks after this service, and where it could go.
    let (module, grace_until): (String, String) = sqlx::query_as("SELECT module, grace_until FROM services WHERE id = ?").bind(id).fetch_one(&app.db).await?;
    let modules = if user.is_admin { super::admin::modules(&app, &settings::load(&app.db).await?) } else { vec![] };
    // The button's date has passed: cancelling "to" it is refused, so the page says why instead.
    let today = billing::today(&app.db).await?;
    // Also while the bank collects the next term: cancelling is refused then (see `service_cancel`).
    let collecting: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM invoice_items i JOIN invoices v ON v.id = i.invoice_id JOIN services sv ON sv.id = i.service_id
                        WHERE sv.id = ? AND i.period = sv.next_due AND v.status = 'unpaid' AND coalesce(v.sepa_file_id, 0) > 0)",
    )
    .bind(id)
    .fetch_one(&app.db)
    .await?;
    let term_begun = service.next_due.as_deref().is_some_and(|due| due <= today.as_str());
    let ctx = context! { actions => Serde(actions), data => Serde(data), has_password, options, plans => Serde(plans), service => Serde(&service), price_plain, module, modules, grace_until, term_begun, collecting };
    // What this service was billed with, so nobody has to search the whole invoice list for it.
    // shortcut: the latest 24 only, add paging when someone keeps a monthly service for longer and asks.
    let billed: Vec<(i64, String, String, i64)> = sqlx::query_as(
        "SELECT v.id, v.status, v.due_date, v.total_cents FROM invoices v
         WHERE v.id IN (SELECT invoice_id FROM invoice_items WHERE service_id = ?) ORDER BY v.id DESC LIMIT 24",
    )
    .bind(id)
    .fetch_all(&app.db)
    .await?;
    let s = settings::load(&app.db).await?;
    let billed: Vec<_> = billed.into_iter().map(|(id, status, due, total)| (id, settings::invoice_number(&s, id), status, due, total)).collect();
    let ctx = context! { billed => Serde(billed), ..ctx };
    render(&app, "service.html", Some(&user), ctx).await
}

#[derive(Deserialize)]
struct CancelForm {
    withdraw: Option<String>,
}

/// Sets or withdraws "cancel at the end of the paid period", as the button says: a second click
/// or a page left open must not undo what the first one did. Only recurring, running services.
async fn service_cancel(State(app): State<App>, user: User, Path(id): Path<i64>, Form(form): Form<CancelForm>) -> Page {
    let service = load_service(&app, &user, id).await?;
    if service.next_due.is_none() || !matches!(service.status.as_str(), "active" | "suspended") {
        return Err(bad(tr("This service cannot be cancelled to the end of its term.")));
    }
    // The date on the button has passed: the term after it is under way and its invoice is open.
    // Cancelling "to" that date would end the service, and delete its data, within the hour.
    let today = billing::today(&app.db).await?;
    if form.withdraw.is_none() && !service.cancel_at_period_end && service.next_due.as_deref().is_some_and(|due| due <= today.as_str()) {
        return Err(bad(tr("The current term has begun and its invoice is still open. Once it is paid, you can cancel to the end of this term.")));
    }
    // The bank is collecting the next term already: it is paid for and runs, so "cancelled to"
    // the date before it would be a promise nobody keeps.
    let collecting: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM invoice_items i JOIN invoices v ON v.id = i.invoice_id JOIN services sv ON sv.id = i.service_id
                        WHERE sv.id = ? AND i.period = sv.next_due AND v.status = 'unpaid' AND coalesce(v.sepa_file_id, 0) > 0)",
    )
    .bind(id)
    .fetch_one(&app.db)
    .await?;
    if form.withdraw.is_none() && collecting {
        return Err(bad(tr("The next term is already being collected by direct debit. Once that has gone through, you can cancel to the end of that term.")));
    }
    sqlx::query("UPDATE services SET cancel_at_period_end = ? WHERE id = ?")
        .bind(form.withdraw.is_none())
        .bind(id)
        .execute(&app.db)
        .await?;
    redirect(&format!("/services/{id}"))
}

/// The module's own actions as (name, button label, question or "").
fn module_actions(data: &serde_json::Map<String, serde_json::Value>) -> impl Iterator<Item = (&str, &str, &str)> {
    data.get("_actions")
        .and_then(|a| a.as_array())
        .into_iter()
        .flatten()
        .map(|a| (a["name"].as_str().unwrap_or_default(), a["label"].as_str().unwrap_or_default(), a["ask"].as_str().unwrap_or_default()))
        .filter(|(name, label, _)| !name.is_empty() && !label.is_empty())
}

#[derive(Deserialize)]
struct PlanForm {
    product_id: i64,
}

/// Moves the service to another plan; an upgrade leads to the invoice for the difference.
async fn service_plan(State(app): State<App>, user: User, Path(id): Path<i64>, Form(form): Form<PlanForm>) -> Page {
    let _one_at_a_time = billing::client_lock(user.id).await;
    load_service(&app, &user, id).await?;
    let today = billing::today(&app.db).await?;
    let changed = match billing::change_plan(&app, id, form.product_id, &today, Some(user.id)).await {
        Ok(changed) => changed,
        // A downgrade asks the module at once; what it answers in detail is not for the client.
        Err(e) => return Err(action_failed(&app, &user, id, e).await),
    };
    match changed {
        Some(invoice_id) => redirect(&format!("/invoices/{invoice_id}")),
        None => redirect(&format!("/services/{id}")),
    }
}

#[derive(Deserialize)]
struct ActionInput {
    #[serde(default)]
    input: String,
}

/// What the client reads when an action on their service failed: the module's own words if it
/// worded them for the client, else a neutral sentence. The detail (it may hold command lines,
/// passwords in them, other clients' sites) goes to the log for the team.
async fn action_failed(app: &App, user: &User, service_id: i64, e: anyhow::Error) -> Error {
    if let Some(message) = e.downcast_ref::<webnoobs_module::ForClient>() {
        return bad(message.0.clone());
    }
    eprintln!("action on service {service_id} failed: {e:#}");
    let line = crate::logf("Action on service #{} failed: {}", &[&service_id.to_string(), &format!("{e:#}")]);
    if let Err(e) = crate::log(&app.db, Some(user.id), &line).await {
        return e.into();
    }
    bad(tr("That did not work. We have been told and will look into it."))
}

/// Runs an action the service's module offers to the client (e.g. "add a domain").
async fn service_custom(State(app): State<App>, user: User, Path((id, name)): Path<(i64, String)>, Form(form): Form<ActionInput>) -> Page {
    let service = load_service(&app, &user, id).await?;
    let stored = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&service.data).unwrap_or_default();
    // Only what the module itself put on offer.
    module_actions(&stored).find(|(offered, ..)| *offered == name).ok_or(Error::NotFound)?;
    let input = form.input.trim();
    // Room for a public SSH key (an RSA one is some 400 to 750 characters); modules check what they get.
    if input.chars().count() > 2000 || input.chars().any(char::is_control) { // characters, as the form's maxlength counts
        return Err(bad(tr("This input is too long or has characters that are not allowed.")));
    }
    if let Err(e) = billing::service_custom(&app, id, &name, input, Some(user.id)).await {
        return Err(action_failed(&app, &user, id, e).await);
    }
    redirect(&format!("/services/{id}"))
}

/// Has the module issue new credentials; they appear on the service page.
async fn service_password(State(app): State<App>, user: User, Path(id): Path<i64>) -> Page {
    load_service(&app, &user, id).await?;
    // A password written by hand has no program behind it that could make a new one.
    if sqlx::query_scalar::<_, String>("SELECT module FROM services WHERE id = ?").bind(id).fetch_one(&app.db).await? == "manual" {
        return Err(Error::NotFound);
    }
    if let Err(e) = billing::service_action(&app, id, crate::plugins::Action::Password, Some(user.id)).await {
        return Err(action_failed(&app, &user, id, e).await);
    }
    redirect(&format!("/services/{id}"))
}

#[derive(Deserialize)]
struct NewTicket {
    subject: String,
    body: String,
}

/// Tells the team about client activity on a ticket, if a team address is configured.
async fn notify_team(app: &App, ticket_id: i64, subject: &str, body: &str) -> anyhow::Result<()> {
    let s = settings::load(&app.db).await?;
    if !s["admin_email"].is_empty() {
        let ctx = context! { id => ticket_id, subject, body };
        mail::send(&app.db, app, &s, mail::To::Addr(&s["admin_email"]), &i18n::default(), "ticket", ctx).await?;
    }
    Ok(())
}

const TICKETS_PER_DAY: i64 = 20;
/// A message is mailed to the other side in full; a form may carry a hundred times this.
const MAX_MESSAGE_CHARS: usize = 20_000;

async fn ticket_new(State(app): State<App>, user: User, Form(form): Form<NewTicket>) -> Page {
    let _one_at_a_time = billing::client_lock(user.id).await;
    let (subject, body) = (form.subject.trim(), form.body.trim());
    if subject.is_empty() || body.is_empty() {
        return Err(bad(tr("Subject and message must not be empty.")));
    }
    // The subject is the first line of the mail to the team: a line break in it would let the
    // client write the start of that mail's text.
    if body.chars().count() > MAX_MESSAGE_CHARS {
        return Err(bad(tr("A message has at most 20000 characters; longer text goes in a file.")));
    }
    if subject.chars().count() > 150 || subject.chars().any(char::is_control) {
        return Err(bad(tr("Please keep the subject to one line of at most 150 characters.")));
    }
    // Every new ticket mails the team, so one account cannot open them without end.
    let today: i64 = sqlx::query_scalar("SELECT count(*) FROM tickets WHERE user_id = ? AND created_at > datetime('now', '-1 day')").bind(user.id).fetch_one(&app.db).await?;
    if today >= TICKETS_PER_DAY {
        return Err(bad(tr("You opened many tickets today. Please write into one of your open tickets.")));
    }
    message_allowed(&app, &user).await?;
    let mut tx = app.tx().await?;
    let id = sqlx::query("INSERT INTO tickets (user_id, subject) VALUES (?, ?)")
        .bind(user.id)
        .bind(subject)
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
    sqlx::query("INSERT INTO ticket_messages (ticket_id, user_id, body) VALUES (?, ?, ?)")
        .bind(id)
        .bind(user.id)
        .bind(body)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    notify_team(&app, id, subject, body).await?;
    redirect(&format!("/tickets/{id}"))
}

/// Loads a ticket the user may see: their own, or any for admins.
async fn load_ticket(app: &App, user: &User, id: i64) -> Result<Ticket, Error> {
    sqlx::query_as(
        "SELECT t.id, t.user_id, u.email, t.subject, t.status
         FROM tickets t JOIN users u ON u.id = t.user_id WHERE t.id = ?",
    )
    .bind(id)
    .fetch_optional(&app.db)
    .await?
    .filter(|t: &Ticket| t.user_id == user.id || user.is_admin || user.is_support)
    .ok_or(Error::NotFound)
}

async fn ticket(State(app): State<App>, user: User, Path(id): Path<i64>) -> Page {
    ticket_page(&app, &user, id, "", false).await
}

/// The ticket with `draft` in the reply field.
async fn ticket_page(app: &App, user: &User, id: i64, draft: &str, internal: bool) -> Page {
    let ticket = load_ticket(app, user, id).await?;
    // Internal notes are for the team's eyes only.
    let messages: Vec<(String, bool, String, String, i64, String, i64, bool)> = sqlx::query_as(
        "SELECT u.name, u.is_admin OR u.is_support, m.body, m.created_at, m.id, m.file_name, coalesce(length(m.file), 0) / 1024 + 1, m.internal
         FROM ticket_messages m
         JOIN users u ON u.id = m.user_id WHERE m.ticket_id = ? AND (m.internal = 0 OR ?) ORDER BY m.id",
    )
    .bind(id)
    .bind(user.is_admin || user.is_support)
    .fetch_all(&app.db)
    .await?;
    // The team's reply templates; clients have none.
    let s = settings::load(&app.db).await?;
    let templates = if user.is_admin || user.is_support { settings::reply_templates(&s["reply_templates"]) } else { vec![] };
    let titles: Vec<String> = templates.into_iter().map(|(title, _)| title).collect();
    // Who on the team has this ticket; only the team sees it.
    let (handler, handled_by_me): (String, bool) =
        sqlx::query_as("SELECT u.name, u.id = ? FROM tickets t JOIN users u ON u.id = t.assigned_to WHERE t.id = ?").bind(user.id).bind(id).fetch_optional(&app.db).await?.unwrap_or_default();
    render(app, "ticket.html", Some(user), context! { ticket => Serde(ticket), messages => Serde(messages), draft, internal, templates => titles, handler, handled_by_me }).await
}

#[derive(Deserialize)]
struct Reply {
    body: String,
    close: Option<String>,
    /// The "Insert" button: put the chosen reply template into the field instead of sending.
    insert: Option<String>,
    #[serde(default)]
    template: String,
    /// The team's tick box: a note the client does not see.
    internal: Option<String>,
}

async fn ticket_reply(State(app): State<App>, user: User, Path(id): Path<i64>, Form(form): Form<Reply>) -> Page {
    let _one_at_a_time = billing::client_lock(user.id).await;
    let ticket = load_ticket(&app, &user, id).await?;
    let body = form.body.trim();
    if form.insert.is_some() {
        // No scripts, so the page comes back with the template added to what is typed so far.
        let s = settings::load(&app.db).await?;
        let templates = settings::reply_templates(&s["reply_templates"]);
        let text = form.template.parse::<usize>().ok().and_then(|n| templates.get(n)).filter(|_| user.id != ticket.user_id);
        let draft = [body, text.map_or("", |(_, text)| text.as_str())].join("\n\n");
        return ticket_page(&app, &user, id, draft.trim(), form.internal.is_some()).await;
    }
    if body.is_empty() && form.close.is_none() {
        return Err(bad(tr("The message must not be empty.")));
    }
    if !body.is_empty() && form.internal.is_some() && (user.is_admin || user.is_support) {
        // No mail, and the ticket stays whose turn it was.
        sqlx::query("INSERT INTO ticket_messages (ticket_id, user_id, body, internal) VALUES (?, ?, ?, 1)").bind(id).bind(user.id).bind(body).execute(&app.db).await?;
    } else if !body.is_empty() {
        post_message(&app, &user, &ticket, body, None).await?;
    }
    if form.close.is_some() {
        sqlx::query("UPDATE tickets SET status = 'closed' WHERE id = ?").bind(id).execute(&app.db).await?;
    }
    redirect(&format!("/tickets/{id}"))
}

/// Each message of a client mails the team. Without a cap one account fills the mail queue, and
/// everybody's password and invoice mails wait behind it.
async fn message_allowed(app: &App, user: &User) -> Result<(), Error> {
    let recent: i64 = sqlx::query_scalar("SELECT count(*) FROM ticket_messages WHERE user_id = ? AND created_at > datetime('now', '-1 hour')")
        .bind(user.id)
        .fetch_one(&app.db)
        .await?;
    if recent >= MESSAGES_PER_HOUR && !user.is_admin {
        return Err(bad(tr("That is a lot of messages in a short time. Please wait a little before writing again.")));
    }
    Ok(())
}

/// Adds a message (for a file: its name as the text) to a ticket, tells the other side by mail
/// and sets whose turn it is.
async fn post_message(app: &App, user: &User, ticket: &Ticket, body: &str, file: Option<&[u8]>) -> Result<(), Error> {
    if body.chars().count() > MAX_MESSAGE_CHARS {
        return Err(bad(tr("A message has at most 20000 characters; longer text goes in a file.")));
    }
    if user.id == ticket.user_id {
        message_allowed(app, user).await?;
    }
    sqlx::query("INSERT INTO ticket_messages (ticket_id, user_id, body, file_name, file) VALUES (?, ?, ?, ?, ?)")
        .bind(ticket.id)
        .bind(user.id)
        .bind(body)
        .bind(if file.is_some() { body } else { "" })
        .bind(file)
        .execute(&app.db)
        .await?;
    if user.id == ticket.user_id {
        notify_team(app, ticket.id, &ticket.subject, body).await?;
    } else {
        let s = settings::load(&app.db).await?;
        let ctx = context! { id => ticket.id, subject => ticket.subject.as_str(), body };
        let lang = mail::user_lang(&app.db, ticket.user_id).await?;
        mail::send(&app.db, app, &s, mail::To::User(ticket.user_id), &lang, "ticket", ctx).await?;
    }
    let status = if user.id == ticket.user_id { "open" } else { "answered" };
    sqlx::query("UPDATE tickets SET status = ? WHERE id = ?").bind(status).bind(ticket.id).execute(&app.db).await?;
    Ok(())
}

/// An answer written by a program through the API, which may close the ticket with it.
pub async fn reply_for(app: &App, user: &User, id: i64, body: &str, close: bool) -> Result<(), Error> {
    let ticket = load_ticket(app, user, id).await?;
    if body.trim().is_empty() {
        return Err(bad(tr("The message must not be empty.")));
    }
    post_message(app, user, &ticket, body.trim(), None).await?;
    if close {
        sqlx::query("UPDATE tickets SET status = 'closed' WHERE id = ?").bind(id).execute(&app.db).await?;
    }
    Ok(())
}

/// Per client, over all their tickets.
const MESSAGES_PER_HOUR: i64 = 30;

const MAX_FILE_BYTES: usize = 5 * 1024 * 1024;
/// Per account and day, so that nobody fills the database with uploads.
const FILES_PER_DAY: i64 = 10;

/// A file name that is harmless in a header and on any disk: ASCII letters, digits, dot, dash
/// and underscore; everything else becomes an underscore.
fn safe_file_name(name: &str) -> String {
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let name: String = name.chars().take(100).map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' }).collect();
    name.trim_matches('.').to_owned()
}

/// Attaches a file to a ticket, as a message of its own.
async fn ticket_file(State(app): State<App>, user: User, Path(id): Path<i64>, mut form: Multipart) -> Page {
    let _one_at_a_time = billing::client_lock(user.id).await;
    let ticket = load_ticket(&app, &user, id).await?;
    // The body limit of this route cuts larger uploads off, which the parser reports as an error.
    let too_big = || bad(tr("The file is too large (5 MB at most)."));
    let mut file = None;
    while let Some(field) = form.next_field().await.map_err(|_| too_big())? {
        if field.name() == Some("file") {
            file = Some((safe_file_name(field.file_name().unwrap_or_default()), field.bytes().await.map_err(|_| too_big())?));
        }
    }
    let Some((name, bytes)) = file.filter(|(name, bytes)| !name.is_empty() && !bytes.is_empty()) else {
        return Err(bad(tr("Please choose a file.")));
    };
    if bytes.len() > MAX_FILE_BYTES {
        return Err(too_big());
    }
    let today: i64 = sqlx::query_scalar("SELECT count(*) FROM ticket_messages WHERE user_id = ? AND file IS NOT NULL AND created_at > datetime('now', '-1 day')")
        .bind(user.id)
        .fetch_one(&app.db)
        .await?;
    // The limit is for clients: the team answers many tickets a day.
    if user.id == ticket.user_id && today >= FILES_PER_DAY {
        return Err(bad(tr("That is enough files for today. Please send further ones tomorrow.")));
    }
    post_message(&app, &user, &ticket, &name, Some(&bytes)).await?;
    redirect(&format!("/tickets/{id}"))
}

async fn ticket_file_get(State(app): State<App>, user: User, Path((id, message)): Path<(i64, i64)>) -> Page {
    load_ticket(&app, &user, id).await?;
    let (name, file): (String, Vec<u8>) = sqlx::query_as("SELECT file_name, file FROM ticket_messages WHERE id = ? AND ticket_id = ? AND file IS NOT NULL")
        .bind(message)
        .bind(id)
        .fetch_optional(&app.db)
        .await?
        .ok_or(Error::NotFound)?;
    // Always a download of unnamed type: an uploaded HTML page must never open as one of ours.
    let headers = [(header::CONTENT_TYPE, "application/octet-stream".to_owned()), (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\""))];
    Ok((headers, file).into_response())
}

#[derive(Deserialize)]
struct Profile {
    name: String,
    company: String,
    address: String,
    #[serde(default)]
    vat_id: String,
    #[serde(default)]
    buyer_reference: String,
    #[serde(default)]
    country: String,
    #[serde(default)]
    invoice_email: String,
}

async fn profile_page(app: &App, user: &User, message: &str) -> Page {
    let (company, address, secret, pending, vat_id, saved_method, buyer_reference, country, invoice_email, pending_email): (String, String, String, String, String, bool, String, String, String, String) =
        sqlx::query_as("SELECT company, address, totp_secret, totp_pending, vat_id, pay_customer != '', buyer_reference, country, invoice_email, pending_email FROM users WHERE id = ?")
            .bind(user.id)
            .fetch_one(&app.db)
            .await?;
    // While two-factor login is being set up, show the new secret as QR code and as text.
    let qr = if pending.is_empty() {
        String::new()
    } else {
        let site = settings::load(&app.db).await?.remove("company_name").filter(|n| !n.is_empty());
        totp::qr_svg(&totp::uri(site.as_deref().unwrap_or("webnoobs"), &user.email, &pending))?
    };
    let sepa = crate::sepa::profile_ctx(app, user).await?;
    let prepaid_only = settings::prepaid_only(&settings::load(&app.db).await?);
    let ctx = context! { company, address, vat_id, buyer_reference, country, invoice_email, message, two_factor => !secret.is_empty(), pending, qr, sepa, saved_method, prepaid_only, pending_email };
    render(app, "profile.html", Some(user), ctx).await
}

async fn profile(State(app): State<App>, user: User) -> Page {
    profile_page(&app, &user, "").await
}

/// Gives up a change of address that waits for its confirmation (a typo, a change of mind): the
/// link mailed there stops working, and the account is as it was before the change was asked for.
async fn email_keep(State(app): State<App>, user: User) -> Page {
    sqlx::query("UPDATE users SET pending_email = '', verify_hash = '' WHERE id = ? AND pending_email != ''").bind(user.id).execute(&app.db).await?;
    redirect("/profile")
}

/// Mails the link that confirms the address once more: the welcome mail got lost or was deleted.
async fn confirm_again(State(app): State<App>, user: User) -> Page {
    // With a change of address under way the link belongs to the new address, not to this one.
    let changing: bool = sqlx::query_scalar("SELECT pending_email != '' FROM users WHERE id = ?").bind(user.id).fetch_one(&app.db).await?;
    if !user.unconfirmed || changing {
        return redirect("/profile");
    }
    // One at a time: requests sent at the same moment would all pass the check below before one of them has written.
    let _one_at_a_time = billing::client_lock(user.id).await;
    let just_sent: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM emails WHERE to_addr = ? AND body LIKE '%/verify/%' AND created_at > datetime('now', '-5 minutes'))",
    )
    .bind(&user.email)
    .fetch_one(&app.db)
    .await?;
    if just_sent {
        return profile_page(&app, &user, &tr("The link was sent a moment ago. Please wait five minutes before asking again.")).await;
    }
    auth::send_verification(&app, user.id).await?;
    profile_page(&app, &user, &tr("The link is on its way again. Please look into your mailbox.")).await
}

async fn profile_save(State(app): State<App>, user: User, Form(form): Form<Profile>) -> Page {
    if !super::name_ok(form.name.trim()) {
        return Err(bad(tr("The name must not be empty.")));
    }
    // These lines are printed on every invoice: one line each (the address a few), and no novel.
    let address = form.address.trim();
    let reference = form.buyer_reference.trim();
    if !super::details_ok(form.company.trim(), address, form.vat_id.trim()) || reference.chars().count() > 200 || reference.chars().any(char::is_control) {
        return Err(bad(tr("Company, address or tax details are too long or have characters that are not allowed.")));
    }
    let country = crate::einvoice::country(&form.country).ok_or_else(|| bad(tr("Please enter the country as a two-letter code such as AT, or leave it empty.")))?;
    let invoice_email = invoice_email(&form.invoice_email)?;
    billing::keep_reverse_charge_parties(&app, user.id, form.vat_id.trim(), &country).await?;
    // A new VAT ID has not been checked yet, so reverse charge is off until the admin looks at it.
    sqlx::query(
        "UPDATE users SET name = ?1, company = ?2, address = ?3, vat_id = ?4,
                reverse_charge = reverse_charge AND vat_id = ?4 AND country = ?7, buyer_reference = ?6, country = ?7, invoice_email = ?8 WHERE id = ?5",
    )
        .bind(form.name.trim())
        .bind(form.company.trim())
        .bind(form.address.trim())
        .bind(form.vat_id.trim())
        .bind(user.id)
        .bind(form.buyer_reference.trim())
        .bind(country)
        .bind(invoice_email)
        .execute(&app.db)
        .await?;
    redirect("/profile")
}

/// The second address for invoices as typed: empty, or something like an address.
pub(super) fn invoice_email(typed: &str) -> Result<&str, Error> {
    let typed = typed.trim();
    if !typed.is_empty() && (!super::email_ok(typed) || typed.len() > 200) {
        return Err(bad(tr("Please enter a valid email address.")));
    }
    Ok(typed)
}

/// Everything we store about the client, as a JSON file (GDPR Art. 15 and 20).
async fn export(State(app): State<App>, user: User) -> Page {
    let s = settings::load(&app.db).await?;
    // The lists come a page at a time; the export wants all of them.
    let (mut services, mut invoice_rows, mut tickets) = (vec![], vec![], vec![]);
    for page in 1.. {
        let q = ListQuery { page: Some(page), ..Default::default() };
        let (s_page, v_page, t_page) = (
            list::<Service>(&app.db, SERVICES, Some(user.id), &q).await?,
            invoices(&app.db, &s, Some(user.id), &q).await?,
            list::<Ticket>(&app.db, TICKETS, Some(user.id), &q).await?,
        );
        let more = s_page.has_next || v_page.has_next || t_page.has_next;
        services.extend(s_page.rows);
        invoice_rows.extend(v_page.rows);
        tickets.extend(t_page.rows);
        if !more {
            break;
        }
    }
    let profile: (String, String, String, String, String, String, String, String, String, String) =
        sqlx::query_as("SELECT name, email, company, address, created_at, vat_id, notes, buyer_reference, country, invoice_email FROM users WHERE id = ?").bind(user.id).fetch_one(&app.db).await?;
    let items: Vec<(i64, String, String, i64)> = sqlx::query_as(
        "SELECT i.invoice_id, i.description, i.details, i.amount_cents FROM invoice_items i
         JOIN invoices v ON v.id = i.invoice_id WHERE v.user_id = ? ORDER BY i.id",
    )
    .bind(user.id)
    .fetch_all(&app.db)
    .await?;
    let messages: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT m.ticket_id, m.created_at, m.body FROM ticket_messages m
         JOIN tickets t ON t.id = m.ticket_id WHERE t.user_id = ?1 AND m.user_id = ?1 ORDER BY m.id",
    )
    .bind(user.id)
    .fetch_all(&app.db)
    .await?;
    // What a module keeps under "_" keys is its own (the service page hides it too).
    for service in &mut services {
        if let Ok(mut stored) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&service.data) {
            stored.retain(|key, _| !key.starts_with('_'));
            service.data = serde_json::Value::Object(stored).to_string();
        }
    }
    let data = serde_json::json!({
        "profile": { "name": profile.0, "email": profile.1, "company": profile.2, "address": profile.3, "registered": profile.4, "vat_id": profile.5, "invoice_reference": profile.7, "country": profile.8, "invoice_email": profile.9, "notes_about_you": profile.6 },
        "account": sqlx::query_as::<_, (String, String, Option<String>)>("SELECT lang, pending_email, last_login_at FROM users WHERE id = ?")
            .bind(user.id).fetch_optional(&app.db).await?
            .map(|(language, pending_email, last_login)| serde_json::json!({ "language": language, "requested_new_email": pending_email, "last_login": last_login })),
        "cancellation_statements": sqlx::query_as::<_, (String, String, String, bool, String, String, String, bool)>(
            "SELECT created_at, name, contract, extraordinary, reason, wanted, email, withdrawal FROM cancellations WHERE user_id = ? ORDER BY id")
            .bind(user.id).fetch_all(&app.db).await?.into_iter()
            .map(|(sent, name, contract, extraordinary, reason, wanted, email, withdrawal)| serde_json::json!({ "withdrawal": withdrawal, "sent": sent, "name": name, "email": email, "contract": contract, "for_cause": extraordinary, "reason": reason, "wanted_date": wanted }))
            .collect::<Vec<_>>(),
        "sepa_mandates": sqlx::query_as::<_, (String, String, String, Option<String>)>("SELECT iban, holder, signed_at, revoked_at FROM mandates WHERE user_id = ? ORDER BY id")
            .bind(user.id).fetch_all(&app.db).await?.into_iter()
            .map(|(iban, holder, given, revoked)| serde_json::json!({ "iban": iban, "holder": holder, "given": given, "revoked": revoked })).collect::<Vec<_>>(),
        "credit": sqlx::query_as::<_, (i64, String, String)>("SELECT amount_cents, note, created_at FROM credits WHERE user_id = ? ORDER BY id")
            .bind(user.id).fetch_all(&app.db).await?.into_iter()
            .map(|(amount_cents, note, at)| serde_json::json!({ "amount_cents": amount_cents, "note": note, "at": at })).collect::<Vec<_>>(),
        "services": services,
        "invoices": invoice_rows,
        "invoice_items": items.iter().map(|(invoice, description, details, cents)| serde_json::json!({ "invoice_id": invoice, "description": description, "details": details, "amount_cents": cents })).collect::<Vec<_>>(),
        "tickets": tickets,
        // shortcut: attached files appear by name only; add them (a zip) when someone asks for them.
        "my_ticket_messages": messages.iter().map(|(ticket, at, body)| serde_json::json!({ "ticket_id": ticket, "at": at, "text": body })).collect::<Vec<_>>(),
    });
    let headers = [
        (header::CONTENT_TYPE, "application/json"),
        (header::CONTENT_DISPOSITION, "attachment; filename=\"my-data.json\""),
    ];
    Ok((headers, serde_json::to_string_pretty(&data)?).into_response())
}

#[derive(Deserialize)]
struct TwoFactor {
    #[serde(default)]
    code: String,
    #[serde(default)]
    current: String,
}

/// Two-factor login: `start` shows a new secret, `confirm` switches it on once a code proves the
/// app has it (needs the password), `off` switches it off again (needs the password).
async fn two_factor(State(app): State<App>, user: User, Path(step): Path<String>, Form(form): Form<TwoFactor>) -> Page {
    match step.as_str() {
        "start" => {
            sqlx::query("UPDATE users SET totp_pending = ? WHERE id = ? AND totp_secret = ''")
                .bind(totp::new_secret()?)
                .bind(user.id)
                .execute(&app.db)
                .await?;
        }
        "confirm" => {
            let pending: String =
                sqlx::query_scalar("SELECT totp_pending FROM users WHERE id = ?").bind(user.id).fetch_one(&app.db).await?;
            // The password too: a session somebody else got hold of must not be able to lock the owner out.
            let hash: String = sqlx::query_scalar("SELECT password_hash FROM users WHERE id = ?").bind(user.id).fetch_one(&app.db).await?;
            if let Some(why) = auth::wrong_password(&app, user.id, &form.current, &hash).await? {
                return profile_page(&app, &user, &why).await;
            }
            let Some(step) = totp::verify(&pending, &form.code, auth::now_unix()?, 0).filter(|_| !pending.is_empty()) else {
                return profile_page(&app, &user, &tr("That code is not right. Please try the current one.")).await;
            };
            sqlx::query("UPDATE users SET totp_secret = totp_pending, totp_pending = '', totp_last_step = ? WHERE id = ?")
                .bind(step as i64)
                .bind(user.id)
                .execute(&app.db)
                .await?;
            crate::log(&app.db, Some(user.id), &crate::logf("Two-factor login switched on", &[])).await?;
        }
        "off" => {
            let hash: String =
                sqlx::query_scalar("SELECT password_hash FROM users WHERE id = ?").bind(user.id).fetch_one(&app.db).await?;
            if let Some(why) = auth::wrong_password(&app, user.id, &form.current, &hash).await? {
                return profile_page(&app, &user, &why).await;
            }
            sqlx::query("UPDATE users SET totp_secret = '', totp_pending = '' WHERE id = ?")
                .bind(user.id)
                .execute(&app.db)
                .await?;
            crate::log(&app.db, Some(user.id), &crate::logf("Two-factor login switched off", &[])).await?;
        }
        _ => return Err(Error::NotFound),
    }
    redirect("/profile")
}

/// Deletes the payment method saved at the gateway; invoices are then paid by hand again.
async fn payment_method_remove(State(app): State<App>, user: User) -> Page {
    let s = settings::load(&app.db).await?;
    let (key, customer): (String, String) = sqlx::query_as("SELECT pay_gateway, pay_customer FROM users WHERE id = ?").bind(user.id).fetch_one(&app.db).await?;
    // The gateway's own words (its address, our customer number there, "401") are for the team.
    if let Err(e) = crate::auth::forget_payment_method(&app, &s, &key, &customer).await {
        crate::log(&app.db, Some(user.id), &crate::logf("The saved payment method could not be removed: {}", &[&format!("{e:#}")])).await?;
        return Err(bad(tr("The saved payment method could not be removed just now. Please try again later.")));
    }
    sqlx::query("UPDATE users SET pay_gateway = '', pay_customer = '' WHERE id = ?").bind(user.id).execute(&app.db).await?;
    redirect("/profile")
}

#[derive(Deserialize)]
struct EmailForm {
    email: String,
    current: String,
}

async fn email_change(State(app): State<App>, user: User, Form(form): Form<EmailForm>) -> Page {
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM users WHERE id = ?").bind(user.id).fetch_one(&app.db).await?;
    if let Some(why) = auth::wrong_password(&app, user.id, &form.current, &hash).await? {
        return profile_page(&app, &user, &why).await;
    }
    let new = form.email.trim();
    if !super::email_ok(new) {
        return profile_page(&app, &user, &tr("Please enter a valid email address.")).await;
    }
    match auth::change_email(&app, &user, new).await? {
        auth::EmailChange::Done => redirect("/profile"),
        auth::EmailChange::Mailed => profile_page(&app, &user, &trf("We sent a link to {}. The new address counts once you open it.", &[new])).await,
        auth::EmailChange::Taken => profile_page(&app, &user, &tr("This email address is already registered.")).await,
        auth::EmailChange::TooSoon => profile_page(&app, &user, &tr("We sent a link a moment ago. A new one can be requested five minutes later.")).await,
    }
}

#[derive(Deserialize)]
struct CloseForm {
    current: String,
}

async fn account_close(State(app): State<App>, user: User, Form(form): Form<CloseForm>) -> Page {
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM users WHERE id = ?").bind(user.id).fetch_one(&app.db).await?;
    if let Some(why) = auth::wrong_password(&app, user.id, &form.current, &hash).await? {
        return profile_page(&app, &user, &why).await;
    }
    let closed = match auth::close_account(&app, user.id).await {
        Err(e) => return Err(e.downcast_ref::<webnoobs_module::ForClient>().map(|m| bad(m.0.clone())).unwrap_or_else(|| e.into())),
        Ok(closed) => closed,
    };
    if !closed {
        return profile_page(&app, &user, &tr("Your account cannot be closed yet: it still has running services, open invoices or credit. Cancel or settle those first, or write to us.")).await;
    }
    redirect("/")
}

#[derive(Deserialize)]
struct PasswordChange {
    current: String,
    password: String,
}

async fn password_change(State(app): State<App>, user: User, Form(form): Form<PasswordChange>) -> Page {
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM users WHERE id = ?")
        .bind(user.id)
        .fetch_one(&app.db)
        .await?;
    if let Some(why) = auth::wrong_password(&app, user.id, &form.current, &hash).await? {
        return profile_page(&app, &user, &why).await;
    }
    if form.password.chars().count() < MIN_PASSWORD_CHARS {
        return profile_page(&app, &user, &tr("The password needs at least 10 characters.")).await;
    }
    let mut tx = app.tx().await?;
    auth::set_password(&mut tx, user.id, &form.password).await?;
    tx.commit().await?;
    // set_password ended every session, including this one; start a fresh one.
    let cookie = auth::login(&app, user.id).await?;
    Ok(([(header::SET_COOKIE, cookie)], Redirect::to("/profile")).into_response())
}
