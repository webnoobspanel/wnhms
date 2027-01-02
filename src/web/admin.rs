//! The admin area. Every handler takes the `Admin` extractor, which rejects everyone else; the
//! three that support staff may open take `Staff`.

use super::{bad, invoices, list, redirect, render, Error, ListQuery, Page, Product, Service, Ticket, PAGE_SIZE, SERVICES, TICKETS};
use crate::auth::{Admin, Staff};
use crate::plugins::{http, Action};
use crate::settings::{self, Kind, Settings, DEFS};
use crate::i18n::{self, tr};
use crate::{billing, logf, mail, parse_cents, App};
use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use axum::{Form, Router};
use minijinja::{context, value::Serde};
use serde::Deserialize;
use std::collections::HashMap;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/admin", get(overview))
        .route("/admin/run", post(run_now))
        .route("/admin/invoices", get(invoice_list))
        .route("/admin/bank", get(bank_form).post(bank_book))
        .route("/admin/invoices/{id}/paid", post(invoice_paid))
        .route("/admin/invoices/{id}/remind", post(invoice_remind))
        .route("/admin/invoices/{id}/cancel", post(invoice_cancel))
        .route("/admin/invoices/{id}/refund", post(invoice_refund))
        .route("/admin/invoices/{id}/refund-part", post(invoice_refund_part))
        .route("/admin/services", get(service_list))
        .route("/admin/services/{id}/access", post(service_access))
        .route("/admin/services/{id}/billing", post(service_billing))
        .route("/admin/services/{id}/grace", post(service_grace))
        .route("/admin/services/{id}/module", post(service_module))
        .route("/admin/services/{id}/{action}", post(service_action))
        .route("/admin/tickets", get(ticket_list))
        .route("/admin/tickets/{id}/assign", post(ticket_assign))
        .route("/admin/clients", get(client_list))
        .route("/admin/clients.csv", get(clients_csv))
        .route("/admin/services.csv", get(services_csv))
        .route("/admin/clients/{id}", get(client).post(client_save))
        .route("/admin/clients/{id}/order", post(client_order))
        .route("/admin/clients/{id}/no-2fa", post(client_no_2fa))
        .route("/admin/clients/{id}/login-as", post(client_login_as))
        .route("/admin/clients/{id}/credit", post(client_credit))
        .route("/admin/clients/{id}/ticket", post(client_ticket))
        .route("/admin/clients/{id}/close", post(client_close))
        .route("/admin/log", get(activity))
        .route("/admin/news", get(news_list).post(news_new))
        .route("/admin/news/{id}", get(news_edit).post(news_save))
        .route("/admin/news/{id}/delete", post(news_delete))
        .route("/admin/help", get(help_list).post(help_new))
        .route("/admin/help/{id}", get(help_edit).post(help_save))
        .route("/admin/help/{id}/delete", post(help_delete))
        .route("/admin/cancellations", get(cancellations))
        .route("/admin/cancellations/{id}/done", post(cancellation_done))
        .route("/admin/clients/{id}/invoice", post(client_invoice))
        .route("/admin/products", get(product_list).post(product_save_new))
        .route("/admin/products/{id}", get(product_edit).post(product_save))
        .route("/admin/products/{id}/options", post(option_new))
        .route("/admin/products/{id}/options/{option}/toggle", post(option_toggle))
        .route("/admin/settings", get(settings_form).post(settings_save))
        .route("/admin/emails", get(email_list).post(email_clients))
        .route("/admin/emails/retry", post(email_retry))
        .route("/admin/promos", get(promo_list).post(promo_new))
        .route("/admin/promos/{code}/toggle", post(promo_toggle))
        .route("/admin/reports", get(reports))
        .route("/admin/reports/{month}", get(invoices_csv))
        .route("/admin/events", get(event_list).post(event_retry))
        .route("/admin/events/test", post(event_test))
        .route("/admin/api", get(token_list).post(token_new))
        .route("/admin/api/{id}/delete", post(token_delete))
}

/// What the running services bring in per month (gross): each at its own price, longer cycles
/// spread over their months. One-time products and services that end with their period are left out.
async fn recurring_per_month(db: &sqlx::SqlitePool) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT coalesce(sum(s.price_cents / CASE p.cycle WHEN 'monthly' THEN 1 WHEN 'quarterly' THEN 3 WHEN 'half-yearly' THEN 6 WHEN 'yearly' THEN 12 END), 0)
         FROM services s JOIN products p ON p.id = s.product_id
         WHERE s.status = 'active' AND NOT s.cancel_at_period_end AND p.cycle != 'once'",
    )
    .fetch_one(db)
    .await
}

async fn overview(State(app): State<App>, Admin(user): Admin) -> Page {
    let stats: (i64, i64, i64, i64, i64, i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT
           -- not the requests to top up credit: nobody owes those
           (SELECT count(*) FROM invoices WHERE status = 'unpaid' AND NOT topup),
           (SELECT coalesce(sum(total_cents), 0) FROM invoices WHERE status = 'unpaid' AND NOT topup),
           -- as the report counts its newest month (see `months`): payments of the month, less its refunds
           (SELECT coalesce(sum(total_cents), 0) FROM invoices
              WHERE paid_at IS NOT NULL AND cancels IS NULL AND NOT topup AND substr(paid_at, 1, 7) = strftime('%Y-%m', 'now'))
           + (SELECT coalesce(sum(c.total_cents), 0) FROM invoices c JOIN invoices o ON o.id = c.cancels
              WHERE o.paid_at IS NOT NULL AND NOT o.topup AND substr(c.created_at, 1, 7) = strftime('%Y-%m', 'now')),
           (SELECT count(*) FROM services WHERE status = 'active'),
           (SELECT count(*) FROM services WHERE status = 'pending'),
           (SELECT count(*) FROM tickets WHERE status = 'open'),
           (SELECT count(*) FROM users WHERE NOT is_admin),
           (SELECT count(*) FROM emails WHERE sent_at IS NULL),
           (SELECT count(*) FROM cancellations WHERE NOT handled),
           (SELECT count(*) FROM events WHERE sent_at IS NULL AND tries > 0)",
    )
    .fetch_one(&app.db)
    .await?;
    let s = settings::load(&app.db).await?;
    let has_product: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM products WHERE active)").fetch_one(&app.db).await?;
    // What a new installation needs before the first client can order and pay. Shown until all is done.
    let setup = [
        (!s["company_address"].is_empty() && !s["tax_id"].is_empty(), tr("Company address and tax number, for the invoices"), "/admin/settings"),
        (
            !s["bank_details"].is_empty() || !s["stripe_secret_key"].is_empty() || crate::sepa::enabled(&s),
            tr("A way to get paid: bank details, Stripe or SEPA direct debit"),
            "/admin/settings",
        ),
        (!s["smtp_url"].is_empty() && !s["mail_from"].is_empty(), tr("Mail delivery (until then mails wait in the queue)"), "/admin/settings"),
        // Without it nobody hears of a new ticket, a cancellation or a set-up that failed.
        (!s["admin_email"].is_empty(), tr("Where the team is mailed about new tickets and problems"), "/admin/settings"),
        (!s["legal_links"].trim().is_empty(), tr("Legal pages: imprint, privacy policy, terms"), "/admin/settings"),
        (has_product, tr("A product to sell"), "/admin/products"),
    ];
    let ctx = context! {
        // The part of the unpaid money that should be here already.
        overdue_cents => sqlx::query_scalar::<_, i64>("SELECT coalesce(sum(total_cents), 0) FROM invoices WHERE status = 'unpaid' AND NOT topup AND due_date < ?")
            .bind(billing::today(&app.db).await?)
            .fetch_one(&app.db)
            .await?,
        setup => Serde(setup.iter().any(|step| !step.0).then_some(setup)),
        unpaid_count => stats.0, unpaid_cents => stats.1, month_cents => stats.2, active_services => stats.3,
        // Nobody reminds these clients: they wait for us to send the bank a collection file.
        debits_waiting => match crate::sepa::enabled(&s) {
            true => sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM invoices v WHERE {}", crate::sepa::COLLECTABLE))).fetch_one(&app.db).await?,
            false => 0i64,
        },
        pending_services => stats.4, open_tickets => stats.5, clients => stats.6, queued_mails => stats.7,
        open_cancellations => stats.8, stuck_events => stats.9,
        recurring_cents => recurring_per_month(&app.db).await?,
        two_factor => sqlx::query_scalar::<_, bool>("SELECT totp_secret != '' FROM users WHERE id = ?").bind(user.id).fetch_one(&app.db).await?,
        failed_mails => sqlx::query_scalar::<_, i64>("SELECT count(*) FROM emails WHERE sent_at IS NULL AND attempts >= ?").bind(mail::MAX_ATTEMPTS).fetch_one(&app.db).await?,
    };
    let untaken_tickets: i64 = sqlx::query_scalar("SELECT count(*) FROM tickets WHERE status = 'open' AND assigned_to IS NULL").fetch_one(&app.db).await?;
    render(&app, "admin/overview.html", Some(&user), context! { untaken_tickets, ..ctx }).await
}

/// Runs the billing job now instead of waiting for the hourly tick.
async fn run_now(State(app): State<App>, _: Admin) -> Page {
    // To its end, also when the admin's connection goes away during a slow module call: a run
    // stopped between suspending a service and noting it would leave that service half-handled.
    let (task_app, today) = (app.clone(), billing::today(&app.db).await?);
    billing::finish(async move { billing::run(&task_app, &today).await }).await?;
    mail::send_pending(&app).await?;
    crate::hooks::deliver(&app).await?;
    redirect("/admin")
}

async fn invoice_list(State(app): State<App>, Admin(user): Admin, Query(q): Query<ListQuery>) -> Page {
    let s = settings::load(&app.db).await?;
    let mut list = invoices(&app.db, &s, None, &q).await?;
    // The column says how an invoice was paid in words, not with the value stored for it.
    for invoice in &mut list.rows {
        invoice.gateway = invoice.gateway.take().map(|stored| match stored.as_str() {
            "manual" => tr("marked as paid by hand"),
            "bank" => tr("Bank transfer"),
            "sepa" => tr("SEPA direct debit"),
            "credit" => tr("with credit"),
            "promo" => tr("Promo code"),
            "free" => tr("no amount due"),
            "stripe" => "Stripe".into(),
            "api" => "API".into(),
            _ => stored,
        });
    }
    let ctx = context! { list => Serde(list) };
    render(&app, "admin/invoices.html", Some(&user), ctx).await
}

async fn bank_form(State(app): State<App>, Admin(user): Admin) -> Page {
    render(&app, "admin/bank.html", Some(&user), context! {}).await
}

/// Whether `line` holds `needle` as a number of its own, not as a piece of a longer one:
/// "RE-00012" is not in "RE-000123", and "11,90" is in neither "111,90" nor "1.011,90".
fn mentions(line: &str, needle: &str) -> bool {
    line.match_indices(needle).any(|(at, _)| {
        let before = line[..at].chars().next_back();
        let after = line[at + needle.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_digit() || c == '.' || c == ',') && !after.is_some_and(|c| c.is_ascii_digit())
    })
}

/// The money amounts written on a line, in cents, each with whether it is a debit: 1190,00 and
/// 1190.00, with thousands grouped 1.190,00 and 1,190.00; "-11,90" and "11,90-" are debits.
/// Dates (30.12.2026, 30.12.) and plain numbers are none.
fn amounts(line: &str) -> Vec<(i64, bool)> {
    let part = |c: char| c.is_ascii_digit() || c == '.' || c == ',';
    let mut found = vec![];
    let mut rest = line;
    while let Some(start) = rest.find(|c: char| c.is_ascii_digit()) {
        let len = rest[start..].find(|c: char| !part(c)).unwrap_or(rest.len() - start);
        let (before, run, after) = (&rest[..start], &rest[start..start + len], &rest[start + len..]);
        rest = after;
        let number = run.trim_end_matches(['.', ',']);
        let Some((whole, frac)) = number.rsplit_once(['.', ',']) else { continue };
        let point = number.as_bytes()[whole.len()] as char;
        // "30.12." is a day, not thirty euros twelve.
        if frac.len() != 2 || (point == '.' && run.ends_with('.')) {
            continue;
        }
        let groups: Vec<&str> = whole.split(['.', ',']).collect();
        let grouped = groups[0].len() <= 3 && groups[1..].iter().all(|g| g.len() == 3) && !whole.contains(point);
        if whole.is_empty() || (groups.len() > 1 && !grouped) {
            continue;
        }
        let Ok(cents) = format!("{}{frac}", groups.concat()).parse::<i64>() else { continue };
        let debit = before.trim_end_matches(' ').ends_with(['-', '−']) || after.starts_with(['-', '−']);
        found.push((cents, debit));
    }
    found
}

/// Whether a statement line is money coming in for this invoice: its number, and its exact amount
/// as the only amount on the line. The payer writes part of the line (the purpose), so an amount
/// merely mentioned there must not count: with a second, different amount on the line nobody can
/// tell here which one arrived, and the team books it by hand. Debits never count (a returned
/// direct debit names the invoice too).
fn pays(line: &str, number: &str, cents: i64) -> bool {
    let line = line.to_lowercase();
    let amounts = amounts(&line);
    mentions(&line, &number.to_lowercase()) && !amounts.is_empty() && amounts.iter().all(|&(amount, debit)| amount == cents && !debit)
}

#[derive(Deserialize)]
struct Statement {
    lines: String,
}

/// Books bank transfers from pasted statement lines: an unpaid invoice whose number and exact
/// amount stand together on one line is marked as paid. Anything less certain is left alone and
/// shown back, for the admin to book by hand.
async fn bank_book(State(app): State<App>, Admin(user): Admin, Form(form): Form<Statement>) -> Page {
    let s = settings::load(&app.db).await?;
    let open: Vec<(i64, i64)> = sqlx::query_as("SELECT id, total_cents FROM invoices WHERE status = 'unpaid' AND total_cents > 0 ORDER BY id").fetch_all(&app.db).await?;
    let lines: Vec<&str> = form.lines.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let (mut booked, mut used) = (vec![], vec![false; lines.len()]);
    for (id, cents) in open {
        let number = settings::invoice_number(&s, id);
        // One line pays one invoice.
        let hit = (0..lines.len()).find(|&n| !used[n] && pays(lines[n], &number, cents));
        if let Some(n) = hit {
            billing::mark_paid(&app, id, "bank", Some(user.id)).await?;
            // Paid another way since the list was read (from the credit an earlier line of this
            // statement brought in, by card): this line's money is then not booked, and the
            // line stays with the unmatched ones for the team to look at.
            if sqlx::query_scalar("SELECT status = 'paid' AND gateway = 'bank' FROM invoices WHERE id = ?").bind(id).fetch_one(&app.db).await? {
                used[n] = true;
                booked.push((id, number, cents));
            }
        }
    }
    let unmatched: Vec<&str> = lines.iter().zip(&used).filter(|(_, used)| !**used).map(|(line, _)| *line).collect();
    render(&app, "admin/bank.html", Some(&user), context! { booked, unmatched => unmatched.join("\n") }).await
}

async fn invoice_paid(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>) -> Page {
    billing::mark_paid(&app, id, "manual", Some(user.id)).await?;
    redirect(&format!("/invoices/{id}"))
}

/// A payment reminder outside the schedule, for a client who asks for the invoice again.
/// The automatic reminders still go out as planned: this one is not counted.
async fn invoice_remind(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>) -> Page {
    // Not for a top-up request (nothing is owed) and not for one in a debit file: the client would pay what is collected anyway.
    let unpaid: Option<(i64, i64)> = sqlx::query_as(
        "SELECT user_id, total_cents FROM invoices WHERE id = ? AND status = 'unpaid' AND NOT topup AND coalesce(sepa_file_id, 0) = 0")
        .bind(id)
        .fetch_optional(&app.db)
        .await?;
    let (client, total) = unpaid.ok_or(Error::NotFound)?;
    let s = settings::load(&app.db).await?;
    // Nor for one that waits for the next debit file or for the charge of a saved card: its
    // page and PDF tell the client to do nothing.
    let invoice = super::client::invoice_any(&app, &s, id).await?.ok_or(Error::NotFound)?;
    if super::client::collected(&app, &s, &invoice).await?.is_some() || super::client::charged(&app, &invoice).await? {
        return Err(Error::NotFound);
    }
    let lang = mail::user_lang(&app.db, client).await?;
    let ctx = context! { id, attach_invoice => id, number => settings::invoice_number(&s, id), total_cents => total, last => false };
    mail::send(&app.db, &app, &s, mail::To::User(client), &lang, "invoice_reminder", ctx).await?;
    crate::log(&app.db, Some(user.id), &logf("Reminder for invoice #{} sent", &[&id.to_string()])).await?;
    redirect(&format!("/invoices/{id}"))
}

async fn invoice_cancel(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>) -> Page {
    billing::cancel_invoice(&app, id, Some(user.id)).await?;
    redirect(&format!("/invoices/{id}"))
}

async fn invoice_refund(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>) -> Page {
    billing::refund_invoice(&app, id, Some(user.id)).await.map_err(|e| bad(format!("{e:#}")))?;
    redirect(&format!("/invoices/{id}"))
}

#[derive(Deserialize)]
struct RefundPart {
    amount: String,
    reason: String,
}

async fn invoice_refund_part(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>, Form(form): Form<RefundPart>) -> Page {
    let cents = parse_cents(&form.amount).ok_or_else(|| bad(tr("Please enter the amount like 9.99.")))?;
    let (document, _) = billing::refund_part(&app, id, cents, &form.reason, Some(user.id)).await.map_err(|e| bad(format!("{e:#}")))?;
    redirect(&format!("/invoices/{document}"))
}

async fn service_list(State(app): State<App>, Admin(user): Admin, Query(q): Query<ListQuery>) -> Page {
    let ctx = context! { list => Serde(list::<Service>(&app.db, SERVICES, None, &q).await?) };
    render(&app, "admin/services.html", Some(&user), ctx).await
}

async fn service_action(State(app): State<App>, Admin(user): Admin, Path((id, action)): Path<(i64, String)>) -> Page {
    let action = Action::parse(&action).ok_or(Error::NotFound)?;
    // The run voids an unpaid invoice with a cancelled service on it, and with it the other new services of that order.
    let shared: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM services s JOIN invoice_items i ON i.service_id = s.id JOIN invoices v ON v.id = i.invoice_id AND v.status = 'unpaid'
                        JOIN invoice_items i2 ON i2.invoice_id = v.id AND i2.service_id != s.id JOIN services s2 ON s2.id = i2.service_id AND s2.status = 'pending'
                        WHERE s.id = ? AND s.status = 'pending')",
    )
    .bind(id)
    .fetch_one(&app.db)
    .await?;
    if shared && matches!(action, Action::Terminate) {
        return Err(bad(tr("This service is part of an unpaid order with other services, and ending it would cancel the whole order. Cancel the invoice instead.")));
    }
    // Module failures (wrong state, unreachable server) are the admin's to read, not a 500.
    billing::service_action(&app, id, action, Some(user.id)).await.map_err(|e| bad(format!("{e:#}")))?;
    redirect(&format!("/services/{id}"))
}

#[derive(Deserialize)]
struct ServiceAccess {
    access: String,
}

/// What the client needs to use a service the team set up by hand (address, user, password):
/// shown on the service page like the data a module hands out.
async fn service_access(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>, Form(form): Form<ServiceAccess>) -> Page {
    let lines: Option<serde_json::Map<String, serde_json::Value>> = form
        .access
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.split_once(':').map(|(key, value)| (key.trim().to_owned(), value.trim().into())))
        .collect();
    // A key with "_" in front is the module's own, like the list of actions it offers.
    let data = lines.filter(|d| form.access.len() <= 2000 && d.keys().all(|key| !key.is_empty() && !key.starts_with('_')));
    let data = data.ok_or_else(|| bad(tr("Access details are for services set up by hand: lines like User: kim, at most 2000 characters.")))?;
    let data = serde_json::Value::Object(data).to_string();
    // Saving the same again is no news for the client, and neither is taking the details away.
    let before: Option<String> = sqlx::query_scalar("SELECT data FROM services WHERE id = ?").bind(id).fetch_optional(&app.db).await?;
    let written = data != "{}" && before.as_deref() != Some(&data);
    let changed: Option<(i64, String, String)> = sqlx::query_as(
        "UPDATE services SET data = ?1 WHERE id = ?2 AND module = 'manual'
         RETURNING user_id, label, (SELECT name FROM products WHERE id = product_id)",
    )
    .bind(data)
    .bind(id)
    .fetch_optional(&app.db)
    .await?;
    let Some((client, label, product)) = changed else {
        return Err(bad(tr("Access details are for services set up by hand: lines like User: kim, at most 2000 characters.")));
    };
    if written {
        // The mail says "has new login details" and links to the page; the details stay out of it.
        let lang = mail::user_lang(&app.db, client).await?;
        let ctx = context! { product, label, service_id => id, action => "password" };
        mail::send(&app.db, &app, &settings::load(&app.db).await?, mail::To::User(client), &lang, "service", ctx).await?;
    }
    crate::log(&app.db, Some(user.id), &logf("Access details of service #{} written by hand", &[&id.to_string()])).await?;
    redirect(&format!("/services/{id}"))
}

#[derive(Deserialize)]
struct ServiceBilling {
    price: String,
    #[serde(default)]
    next_due: String,
}

/// Sets what a service costs from its next renewal on and when that is: a negotiated price, a
/// free month as goodwill. Not while an invoice of the service is open: paying it would move the
/// due date on from the old one.
async fn service_billing(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>, Form(form): Form<ServiceBilling>) -> Page {
    let price = parse_cents(&form.price).ok_or_else(|| bad(tr("Please enter the price like 9.99.")))?;
    // A term that was invoiced once (paid and refunded, say) is never invoiced again: moved
    // onto its day, the service would run on without invoice, reminder or suspension.
    if sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM services sv JOIN invoice_items i ON i.service_id = sv.id AND i.period = ?2 WHERE sv.id = ?1 AND sv.next_due != ?2)",
    )
    .bind(id)
    .bind(form.next_due.trim())
    .fetch_one(&app.db)
    .await?
    {
        return Err(bad(tr("The term from that day on was invoiced already, so the service would not be invoiced again. Please choose another day.")));
    }
    let changed = sqlx::query(
        // What the client paid stays on record, as at a plan change (billing::apply_plan_now):
        // a later move to a higher plan is priced against it, not against the price set here.
        "UPDATE services SET price_cents = ?1, next_due = CASE WHEN next_due IS NULL THEN NULL ELSE ?2 END,
            term_price_cents = max(price_cents - (SELECT coalesce(sum(json_extract(value, '$.price')), 0) FROM json_each(services.options)),
                CASE WHEN term_price_due > ?4 THEN term_price_cents ELSE 0 END),
            term_price_due = CASE WHEN term_price_due > ?4 AND term_price_cents > price_cents - (SELECT coalesce(sum(json_extract(value, '$.price')), 0) FROM json_each(services.options))
                THEN term_price_due ELSE coalesce(next_due, '') END
         WHERE id = ?3 AND status IN ('active', 'suspended') AND (next_due IS NULL OR date(?2) = ?2)
           AND NOT EXISTS (SELECT 1 FROM invoice_items i JOIN invoices v ON v.id = i.invoice_id WHERE i.service_id = ?3 AND v.status = 'unpaid')",
    )
    .bind(price)
    .bind(form.next_due.trim())
    .bind(id)
    .bind(billing::today(&app.db).await?)
    .execute(&app.db)
    .await?;
    if changed.rows_affected() == 0 {
        return Err(bad(tr("Not changed: the service needs to be running, without an open invoice, and the date a valid one.")));
    }
    let line = logf("Service #{}: price {} and next due date {} set by hand", &[&id.to_string(), &i18n::money(&i18n::default(), price), form.next_due.trim()]);
    crate::log(&app.db, Some(user.id), &line).await?;
    redirect(&format!("/services/{id}"))
}

#[derive(Deserialize)]
struct ServiceGrace {
    until: String,
}

/// The client has promised to pay: until that day the billing run leaves the service alone.
async fn service_grace(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>, Form(form): Form<ServiceGrace>) -> Page {
    let until = form.until.trim();
    if !billing::set_grace(&app, id, until, &billing::today(&app.db).await?).await? {
        return Err(bad(tr("Not changed: the service needs to be running and the date a valid one.")));
    }
    crate::log(&app.db, Some(user.id), &logf("Service #{}: no suspension for an unpaid invoice until {}", &[&id.to_string(), if until.is_empty() { "-" } else { until }])).await?;
    redirect(&format!("/services/{id}"))
}

#[derive(Deserialize)]
struct ServiceModule {
    module: String,
}

/// Hands a service to another module, for an account that was moved to another server by hand
/// or a module that got a new name. Nothing is called: this only says who is asked from now on.
async fn service_module(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>, Form(form): Form<ServiceModule>) -> Page {
    let s = settings::load(&app.db).await?;
    if !modules(&app, &s).contains(&form.module) {
        return Err(bad(tr("Unknown provisioning module.")));
    }
    let changed = sqlx::query("UPDATE services SET module = ? WHERE id = ?").bind(&form.module).bind(id).execute(&app.db).await?;
    if changed.rows_affected() == 0 {
        return Err(Error::NotFound);
    }
    crate::log(&app.db, Some(user.id), &logf("Service #{} handed to module {}", &[&id.to_string(), &form.module])).await?;
    redirect(&format!("/services/{id}"))
}

async fn ticket_list(State(app): State<App>, Staff(user): Staff, Query(q): Query<ListQuery>) -> Page {
    // shortcut: all tickets somebody handles, not only this page's; join it into TICKETS when that gets slow.
    // What this person took and has not finished, whatever page or filter the list is on.
    let mine: Vec<(i64, String)> = sqlx::query_as("SELECT id, subject FROM tickets WHERE assigned_to = ? AND status != 'closed' ORDER BY status = 'answered', id LIMIT 30")
        .bind(user.id)
        .fetch_all(&app.db)
        .await?;
    let handlers: HashMap<String, String> =
        sqlx::query_as("SELECT CAST(t.id AS TEXT), u.name FROM tickets t JOIN users u ON u.id = t.assigned_to").fetch_all(&app.db).await?.into_iter().collect();
    let ctx = context! { list => Serde(list::<Ticket>(&app.db, TICKETS, None, &q).await?), handlers => Serde(handlers), mine => Serde(mine) };
    render(&app, "admin/tickets.html", Some(&user), ctx).await
}

/// "I take this ticket", or hands it back when it already is this person's. Taking one that a
/// colleague has is allowed: they may be away.
async fn ticket_assign(State(app): State<App>, Staff(user): Staff, Path(id): Path<i64>) -> Page {
    let taken: Option<bool> = sqlx::query_scalar("UPDATE tickets SET assigned_to = CASE WHEN assigned_to IS ?1 THEN NULL ELSE ?1 END WHERE id = ?2 RETURNING assigned_to IS NOT NULL")
        .bind(user.id)
        .bind(id)
        .fetch_optional(&app.db)
        .await?;
    let line = if taken.ok_or(Error::NotFound)? { logf("Ticket #{} taken", &[&id.to_string()]) } else { logf("Ticket #{} handed back", &[&id.to_string()]) };
    crate::log(&app.db, Some(user.id), &line).await?;
    redirect(&format!("/tickets/{id}"))
}

#[derive(serde::Serialize, sqlx::FromRow)]
pub struct Client {
    id: i64,
    email: String,
    name: String,
    company: String,
    address: String,
    is_admin: bool,
    created_at: String,
    vat_id: String,
    buyer_reference: String,
    country: String,
    reverse_charge: bool,
    notes: String,
    is_support: bool,
    invoice_email: String,
}

async fn client_list(State(app): State<App>, Staff(user): Staff, Query(q): Query<ListQuery>) -> Page {
    let page = q.page();
    let search = q.q.as_deref().unwrap_or_default().trim();
    let (rows, has_next) = client_rows(&app.db, page, search).await?;
    let ctx = context! { search, list => context! { rows => Serde(rows), page, has_next, status => "", q => search } };
    render(&app, "admin/clients.html", Some(&user), ctx).await
}

/// One page of clients, newest first, and whether another page follows. `search` matches part
/// of a name, company or email address; empty lists everyone.
pub async fn client_rows(db: &sqlx::SqlitePool, page: i64, search: &str) -> sqlx::Result<(Vec<Client>, bool)> {
    let mut rows: Vec<Client> = sqlx::query_as(
        "SELECT id, email, name, company, address, is_admin, created_at, vat_id, buyer_reference, country, reverse_charge, notes, is_support, invoice_email FROM users
         WHERE ?1 = '' OR instr(replace(replace(replace(lower(name || char(10) || company || char(10) || email), 'Ä', 'ä'), 'Ö', 'ö'), 'Ü', 'ü'), replace(replace(replace(lower(?1), 'Ä', 'ä'), 'Ö', 'ö'), 'Ü', 'ü')) > 0
         ORDER BY id DESC LIMIT ?2 OFFSET ?3",
    )
    .bind(search)
    .bind(PAGE_SIZE + 1)
    .bind((page - 1) * PAGE_SIZE)
    .fetch_all(db)
    .await?;
    let has_next = rows.len() as i64 > PAGE_SIZE;
    rows.truncate(PAGE_SIZE as usize);
    Ok((rows, has_next))
}

// ---- promo codes ----------------------------------------------------------------------------

async fn promo_list(State(app): State<App>, Admin(user): Admin) -> Page {
    let promos: Vec<(String, i64, i64, i64, bool, String, bool)> =
        sqlx::query_as("SELECT code, percent, uses, max_uses, active, valid_until, valid_until != '' AND valid_until < date('now', 'localtime') FROM promo_codes ORDER BY created_at DESC, code")
            .fetch_all(&app.db)
            .await?;
    render(&app, "admin/promos.html", Some(&user), context! { promos => Serde(promos) }).await
}

#[derive(Deserialize)]
struct PromoForm {
    code: String,
    percent: i64,
    #[serde(default)]
    max_uses: String,
    #[serde(default)]
    valid_until: String,
}

async fn promo_new(State(app): State<App>, Admin(user): Admin, Form(form): Form<PromoForm>) -> Page {
    let code = form.code.trim().to_uppercase();
    let max_uses = if form.max_uses.trim().is_empty() { Some(0) } else { form.max_uses.trim().parse().ok().filter(|n| *n >= 0) };
    let (true, true, Some(max_uses)) =
        (!code.is_empty() && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'), (1..=100).contains(&form.percent), max_uses)
    else {
        return Err(bad(tr("A code is letters and digits, the discount 1 to 100 percent, the limit a number.")));
    };
    // Empty, or a day as the date field sends it (2027-01-31).
    let valid_until = form.valid_until.trim();
    if !sqlx::query_scalar::<_, bool>("SELECT ?1 = '' OR date(?1) IS ?1").bind(valid_until).fetch_one(&app.db).await? {
        return Err(bad(tr("Please enter the last day as a date, e.g. 2027-01-31.")));
    }
    let inserted = sqlx::query("INSERT INTO promo_codes (code, percent, max_uses, valid_until) VALUES (?, ?, ?, ?) ON CONFLICT DO NOTHING")
        .bind(&code)
        .bind(form.percent)
        .bind(max_uses)
        .bind(valid_until)
        .execute(&app.db)
        .await?;
    if inserted.rows_affected() == 0 {
        return Err(bad(tr("This code exists already.")));
    }
    crate::log(&app.db, Some(user.id), &logf("Promo code {} created", &[&code])).await?;
    redirect("/admin/promos")
}

/// What a switch button asks for: on (the field is there) or off. The button says which, so a
/// second click, a page left open or a colleague who was faster must not turn it into the opposite.
#[derive(Deserialize)]
struct Switch {
    on: Option<String>,
}

async fn promo_toggle(State(app): State<App>, Admin(_): Admin, Path(code): Path<String>, Form(form): Form<Switch>) -> Page {
    sqlx::query("UPDATE promo_codes SET active = ? WHERE code = ?").bind(form.on.is_some()).bind(code).execute(&app.db).await?;
    redirect("/admin/promos")
}

// ---- reports --------------------------------------------------------------------------------

/// The report's rows. A payment counts in the month it came in and stays there; a refund counts
/// negative in the month of its cancellation or correction document (a closed month does not
/// change later). Without credit top-ups: that money counts when the credit pays an invoice,
/// or it would be in here twice.
async fn months(db: &sqlx::SqlitePool) -> Result<Vec<(String, i64, i64, i64, i64)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT month, sum(documents), sum(invoiced), sum(tax), sum(received) FROM (
            SELECT substr(created_at, 1, 7) AS month, 1 AS documents, total_cents AS invoiced, tax_cents AS tax, 0 AS received
              FROM invoices WHERE NOT topup
            UNION ALL
            SELECT substr(paid_at, 1, 7), 0, 0, 0, total_cents FROM invoices WHERE paid_at IS NOT NULL AND cancels IS NULL AND NOT topup
            UNION ALL
            SELECT substr(c.created_at, 1, 7), 0, 0, 0, c.total_cents FROM invoices c JOIN invoices o ON o.id = c.cancels WHERE o.paid_at IS NOT NULL AND NOT o.topup
         ) GROUP BY month ORDER BY month DESC LIMIT 36",
    )
    .fetch_all(db)
    .await
}

/// Per month: what was invoiced (cancellation documents count negative, so cancelled invoices
/// drop out) and what was received.
async fn reports(State(app): State<App>, Admin(user): Admin) -> Page {
    let months = months(&app.db).await?;
    render(&app, "admin/reports.html", Some(&user), context! { months => Serde(months) }).await
}

/// A spreadsheet cell: quoted, and text that a spreadsheet would run as a formula is defused.
pub(super) fn csv_cell(text: &str) -> String {
    let guard = if text.starts_with(['=', '+', '-', '@', '\t', '\r']) { "'" } else { "" };
    format!("\"{guard}{}\"", text.replace('"', "\"\""))
}

/// All clients as the file `webnoobs import clients` reads: for a newsletter tool, the tax
/// adviser, or moving to another installation. The team and closed accounts are left out.
async fn clients_csv(State(app): State<App>, Admin(user): Admin) -> Page {
    let rows: Vec<[String; 7]> = sqlx::query_as::<_, (String, String, String, String, String, String, String)>(
        "SELECT email, name, company, address, vat_id, country, lang FROM users
         WHERE NOT is_admin AND NOT is_support AND password_hash != '' ORDER BY id",
    )
    .fetch_all(&app.db)
    .await?
    .into_iter()
    .map(|r| [r.0, r.1, r.2, r.3, r.4, r.5, r.6])
    .collect();
    let mut csv = "\u{feff}email,name,company,address,vat_id,country,lang\r\n".to_owned();
    for row in &rows {
        csv += &row.each_ref().map(|cell| csv_cell(cell)).join(",");
        csv += "\r\n";
    }
    crate::log(&app.db, Some(user.id), &logf("Client list downloaded ({} clients)", &[&rows.len().to_string()])).await?;
    let headers = [
        (axum::http::header::CONTENT_TYPE, "text/csv; charset=utf-8"),
        (axum::http::header::CONTENT_DISPOSITION, "attachment; filename=\"clients.csv\""),
    ];
    Ok(axum::response::IntoResponse::into_response((headers, csv)))
}

/// The running services as the file `webnoobs import services` reads, each at its own price.
/// The module's data (accounts, passwords) is not in it: the accounts themselves do not move.
async fn services_csv(State(app): State<App>, Admin(user): Admin) -> Page {
    let rows: Vec<(String, String, String, i64, Option<String>)> = sqlx::query_as(
        "SELECT u.email, p.name, s.label, s.price_cents, s.next_due FROM services s
         JOIN users u ON u.id = s.user_id JOIN products p ON p.id = s.product_id
         WHERE s.status IN ('active', 'suspended') ORDER BY s.id",
    )
    .fetch_all(&app.db)
    .await?;
    let mut csv = "\u{feff}email,product,label,price,next_due\r\n".to_owned();
    for (email, product, label, cents, due) in &rows {
        let price = format!("{}.{:02}", cents / 100, cents % 100);
        csv += &[email.as_str(), product, label, &price, due.as_deref().unwrap_or("")].map(csv_cell).join(",");
        csv += "\r\n";
    }
    crate::log(&app.db, Some(user.id), &logf("Service list downloaded ({} services)", &[&rows.len().to_string()])).await?;
    let headers = [
        (axum::http::header::CONTENT_TYPE, "text/csv; charset=utf-8"),
        (axum::http::header::CONTENT_DISPOSITION, "attachment; filename=\"services.csv\""),
    ];
    Ok(axum::response::IntoResponse::into_response((headers, csv)))
}

/// All documents of one month (`2026-12`) for the bookkeeper, as a CSV file a spreadsheet opens.
async fn invoices_csv(State(app): State<App>, Admin(_): Admin, Path(month): Path<String>) -> Page {
    // Digits and a dash only: the month also goes into the file name header.
    let month = month
        .strip_suffix(".csv")
        .filter(|m| m.len() == 7 && m.bytes().all(|b| b.is_ascii_digit() || b == b'-'))
        .ok_or(Error::NotFound)?;
    let s = settings::load(&app.db).await?;
    let rows: Vec<(i64, String, String, String, i64, i64, i64, String, Option<String>, Option<String>, Option<i64>, Option<String>, bool)> = sqlx::query_as(
        "SELECT v.id, substr(v.created_at, 1, 10),
                -- As on the document: a later change of name, or the account's closure, does not reach back.
                CASE WHEN v.parties != '' THEN json_extract(v.parties, '$.name') ELSE u.name END,
                CASE WHEN v.parties != '' THEN json_extract(v.parties, '$.company') ELSE u.company END, v.total_cents, v.tax_cents, v.tax_rate_bp,
                v.status, substr(v.paid_at, 1, 10), v.gateway, v.cancels,
                CASE WHEN v.parties != '' THEN json_extract(v.parties, '$.country') ELSE u.country END, v.topup
         FROM invoices v JOIN users u ON u.id = v.user_id WHERE substr(v.created_at, 1, 7) = ? ORDER BY v.id",
    )
    .bind(month)
    .fetch_all(&app.db)
    .await?;
    // German spreadsheets expect semicolons and decimal commas, the rest of the world commas and points.
    let (sep, point) = if crate::i18n::base(&crate::i18n::current()) == "de" { (";", ",") } else { (",", ".") };
    let amount = |cents: i64| format!("{}{}{point}{:02}", if cents < 0 { "-" } else { "" }, cents.abs() / 100, cents.abs() % 100);
    let head = ["Number", "Date", "Client", "Company", "Net", "VAT rate %", "VAT", "Gross", "Status", "Paid on", "Paid with", "Cancels", "Country", "Credit top-up"];
    // The BOM makes Excel read the file as UTF-8.
    let mut csv = format!("\u{feff}{}\r\n", head.map(|h| csv_cell(&tr(h))).join(sep));
    for (id, date, name, company, total, tax, rate, status, paid_at, gateway, cancels, country, topup) in rows {
        let cells = [
            csv_cell(&settings::invoice_number(&s, id)),
            csv_cell(&date),
            csv_cell(&name),
            csv_cell(&company),
            amount(total - tax),
            amount(rate),
            amount(tax),
            amount(total),
            csv_cell(&tr(&status)),
            csv_cell(paid_at.as_deref().unwrap_or("")),
            csv_cell(gateway.as_deref().unwrap_or("")),
            csv_cell(&cancels.map(|c| settings::invoice_number(&s, c)).unwrap_or_default()),
            // For the One-Stop-Shop return: VAT by the client's country.
            csv_cell(country.as_deref().unwrap_or("")),
            csv_cell(&if topup { tr("Credit top-up") } else { String::new() }),
        ];
        csv += &cells.join(sep);
        csv += "\r\n";
    }
    let headers = [
        (axum::http::header::CONTENT_TYPE, "text/csv; charset=utf-8".to_owned()),
        (axum::http::header::CONTENT_DISPOSITION, format!("attachment; filename=\"invoices-{month}.csv\"")),
    ];
    Ok(axum::response::IntoResponse::into_response((headers, csv)))
}

// ---- API tokens ---------------------------------------------------------------------------

async fn token_page(app: &App, user: &crate::auth::User, new_token: &str) -> Page {
    let tokens: Vec<(i64, String, String, String, Option<String>, bool)> = sqlx::query_as(
        "SELECT t.id, t.name, u.name, t.created_at, t.last_used_at, t.read_only FROM api_tokens t JOIN users u ON u.id = t.user_id ORDER BY t.id",
    )
    .fetch_all(&app.db)
    .await?;
    let ctx = context! { tokens => Serde(tokens), new_token, base_url => &*app.base_url };
    render(app, "admin/api.html", Some(user), ctx).await
}

/// What went to the event webhook and what is still waiting: the place to look when the
/// receiving system says it never heard of something.
async fn event_list(State(app): State<App>, Admin(user): Admin) -> Page {
    let events: Vec<(i64, String, String, String, Option<String>, i64)> =
        sqlx::query_as("SELECT id, event, data, created_at, sent_at, tries FROM events ORDER BY id DESC LIMIT 100").fetch_all(&app.db).await?;
    let hook_set = !settings::load(&app.db).await?["hook_url"].is_empty();
    render(&app, "admin/events.html", Some(&user), context! { events => Serde(events), hook_set, max_tries => crate::hooks::MAX_TRIES }).await
}

/// After the receiving system is repaired: everything unsent is due at once, also what was
/// given up on. The sender picks it up within seconds.
async fn event_retry(State(app): State<App>, Admin(user): Admin) -> Page {
    let again = sqlx::query("UPDATE events SET tries = 0, next_try = datetime('now') WHERE sent_at IS NULL").execute(&app.db).await?.rows_affected();
    crate::log(&app.db, Some(user.id), &logf("Events for the webhook are tried again: {}", &[&again.to_string()])).await?;
    redirect("/admin/events")
}

/// For setting the webhook up: an event that means nothing, to see whether the other side answers.
async fn event_test(State(app): State<App>, Admin(_): Admin) -> Page {
    sqlx::query("INSERT INTO events (event, data) VALUES ('test.ping', '{}')").execute(&app.db).await?;
    redirect("/admin/events")
}

async fn token_list(State(app): State<App>, Admin(user): Admin) -> Page {
    token_page(&app, &user, "").await
}

#[derive(Deserialize)]
struct TokenForm {
    name: String,
    read_only: Option<String>,
}

/// Makes a token and shows it once; only its hash is kept.
async fn token_new(State(app): State<App>, Admin(user): Admin, Form(form): Form<TokenForm>) -> Page {
    if form.name.trim().is_empty() {
        return Err(bad(tr("The name must not be empty.")));
    }
    let token = crate::random_token()?;
    sqlx::query("INSERT INTO api_tokens (user_id, name, token_hash, read_only) VALUES (?, ?, ?, ?)")
        .bind(user.id)
        .bind(form.name.trim())
        .bind(crate::sha256_hex(&token))
        .bind(form.read_only.is_some())
        .execute(&app.db)
        .await?;
    crate::log(&app.db, Some(user.id), &logf("API token {} created", &[form.name.trim()])).await?;
    token_page(&app, &user, &token).await
}

async fn token_delete(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>) -> Page {
    sqlx::query("DELETE FROM api_tokens WHERE id = ?").bind(id).execute(&app.db).await?;
    crate::log(&app.db, Some(user.id), &logf("API token #{} deleted", &[&id.to_string()])).await?;
    redirect("/admin/api")
}

#[derive(Deserialize)]
struct TicketForClient {
    subject: String,
    body: String,
}

/// The team writes first: a ticket in the client's name with the team's message in it. The
/// client is told by mail like for any answer and replies in their client area.
async fn client_ticket(State(app): State<App>, Staff(user): Staff, Path(id): Path<i64>, Form(form): Form<TicketForClient>) -> Page {
    let ticket = ticket_for(&app, &user, id, &form.subject, &form.body).await?;
    redirect(&format!("/tickets/{ticket}"))
}

/// The team opens a ticket with a client, who gets it by mail. Shared with the API.
pub async fn ticket_for(app: &App, user: &crate::auth::User, id: i64, subject: &str, body: &str) -> Result<i64, Error> {
    let (subject, body) = (subject.trim(), body.trim());
    if subject.is_empty() || body.is_empty() {
        return Err(bad(tr("Subject and message must not be empty.")));
    }
    if subject.chars().count() > 150 || subject.chars().any(char::is_control) {
        return Err(bad(tr("Please keep the subject to one line of at most 150 characters.")));
    }
    // Not for the team's own accounts, and not for closed ones (their password hash is empty).
    sqlx::query_scalar::<_, i64>("SELECT id FROM users WHERE id = ? AND NOT is_admin AND NOT is_support AND password_hash != ''")
        .bind(id)
        .fetch_optional(&app.db)
        .await?
        .ok_or(Error::NotFound)?;
    let s = settings::load(&app.db).await?;
    let mut tx = app.tx().await?;
    let ticket = sqlx::query("INSERT INTO tickets (user_id, subject, status) VALUES (?, ?, 'answered')").bind(id).bind(subject).execute(&mut *tx).await?.last_insert_rowid();
    sqlx::query("INSERT INTO ticket_messages (ticket_id, user_id, body) VALUES (?, ?, ?)").bind(ticket).bind(user.id).bind(body).execute(&mut *tx).await?;
    let lang = mail::user_lang(&mut *tx, id).await?;
    mail::send(&mut *tx, app, &s, mail::To::User(id), &lang, "ticket", context! { id => ticket, subject, body }).await?;
    tx.commit().await?;
    Ok(ticket)
}

/// Support staff see this page too, without its forms (the template leaves them out).
async fn client(State(app): State<App>, Staff(user): Staff, Path(id): Path<i64>) -> Page {
    let client: Client =
        sqlx::query_as("SELECT id, email, name, company, address, is_admin, created_at, vat_id, buyer_reference, country, reverse_charge, notes, is_support, invoice_email FROM users WHERE id = ?")
            .bind(id)
            .fetch_optional(&app.db)
            .await?
            .ok_or(Error::NotFound)?;
    let s = settings::load(&app.db).await?;
    let (owner, q) = (Some(id), ListQuery::default());
    let products: Vec<(i64, String, String)> =
        sqlx::query_as("SELECT id, name, ask FROM products WHERE active ORDER BY name").fetch_all(&app.db).await?;
    let unconfirmed: bool =
        sqlx::query_scalar("SELECT NOT email_verified AND password_hash != '' FROM users WHERE id = ?").bind(id).fetch_one(&app.db).await?;
    let two_factor: bool =
        sqlx::query_scalar("SELECT totp_secret != '' FROM users WHERE id = ?").bind(id).fetch_one(&app.db).await?;
    let credits: Vec<(i64, String, String)> =
        sqlx::query_as("SELECT amount_cents, note, created_at FROM credits WHERE user_id = ? ORDER BY id DESC LIMIT 20").bind(id).fetch_all(&app.db).await?;
    let last_login: String = sqlx::query_scalar("SELECT last_login_at FROM users WHERE id = ?").bind(id).fetch_one(&app.db).await?;
    let ctx = context! {
        two_factor,
        last_login,
        credits => Serde(credits),
        closed => open_account(&app, id).await.is_err(),
        credit_cents => billing::credit_balance(&app.db, id).await?,
        products => Serde(products),
        unconfirmed,
        client => Serde(client),
        services => Serde(list::<Service>(&app.db, SERVICES, owner, &q).await?),
        invoices => Serde(invoices(&app.db, &s, owner, &q).await?),
        tickets => Serde(list::<Ticket>(&app.db, TICKETS, owner, &q).await?),
    };
    render(&app, "admin/client.html", Some(&user), ctx).await
}

async fn client_close(State(app): State<App>, Admin(_): Admin, Path(id): Path<i64>) -> Page {
    sqlx::query_scalar::<_, i64>("SELECT id FROM users WHERE id = ?").bind(id).fetch_optional(&app.db).await?.ok_or(Error::NotFound)?;
    if !crate::auth::close_account(&app, id).await.map_err(|e| bad(format!("{e:#}")))? {
        return Err(bad(tr("This account cannot be closed yet: it still has running services, open invoices or credit, or it belongs to the team.")));
    }
    redirect(&format!("/admin/clients/{id}"))
}

/// To see what the client sees. Not for members of the team: that would hand out their rights.
async fn client_login_as(State(app): State<App>, Admin(user): Admin, headers: axum::http::HeaderMap, Path(id): Path<i64>) -> Page {
    let (team, closed): (bool, bool) =
        sqlx::query_as("SELECT is_admin OR is_support, password_hash = '' FROM users WHERE id = ?").bind(id).fetch_optional(&app.db).await?.ok_or(Error::NotFound)?;
    if team {
        return Err(bad(tr("Members of the team log in themselves.")));
    }
    if closed {
        return Err(bad(tr("This account is closed.")));
    }
    crate::log(&app.db, Some(user.id), &logf("Logged in as client #{}", &[&id.to_string()])).await?;
    let cookie = crate::auth::login_as(&app, &headers, id).await?;
    Ok(axum::response::IntoResponse::into_response(([(axum::http::header::SET_COOKIE, cookie)], axum::response::Redirect::to("/dashboard"))))
}

/// For a client who lost their authenticator app.
async fn client_no_2fa(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>) -> Page {
    sqlx::query("UPDATE users SET totp_secret = '', totp_pending = '' WHERE id = ?").bind(id).execute(&app.db).await?;
    crate::log(&app.db, Some(user.id), &logf("Two-factor login switched off for client #{}", &[&id.to_string()])).await?;
    redirect(&format!("/admin/clients/{id}"))
}

#[derive(Deserialize)]
struct ClientForm {
    name: String,
    email: String,
    company: String,
    address: String,
    #[serde(default)]
    vat_id: String,
    #[serde(default)]
    buyer_reference: String,
    #[serde(default)]
    country: String,
    #[serde(default)]
    reverse_charge: Option<String>,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    is_support: Option<String>,
    /// Left as it is when the form does not send it.
    invoice_email: Option<String>,
}

async fn client_save(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>, Form(form): Form<ClientForm>) -> Page {
    // Closing removed the personal data; saving the form would write some back.
    open_account(&app, id).await?;
    let (name, email) = (form.name.trim(), form.email.trim());
    if !super::name_ok(name) || !super::email_ok(email) {
        return Err(bad(tr("Please enter your name and a valid email address.")));
    }
    // As the client's own form: what is saved here, they must be able to save again.
    let reference = form.buyer_reference.trim();
    if !super::details_ok(form.company.trim(), form.address.trim(), form.vat_id.trim()) || reference.chars().count() > 200 || reference.chars().any(char::is_control) {
        return Err(bad(tr("Company, address or tax details are too long or have characters that are not allowed.")));
    }
    if email.len() > 254 || email.chars().any(char::is_whitespace) {
        return Err(bad(tr("Please enter your name and a valid email address.")));
    }
    let country = crate::einvoice::country(&form.country).ok_or_else(|| bad(tr("Please enter the country as a two-letter code such as AT, or leave it empty.")))?;
    let invoice_email = form.invoice_email.as_deref().map(super::client::invoice_email).transpose()?;
    // A corrected address must end what went to the old one: reset links asked for from the old
    // (perhaps mistyped, perhaps someone else's) mailbox, and a change of address still waiting.
    let before: Option<String> = sqlx::query_scalar("SELECT email FROM users WHERE id = ?").bind(id).fetch_optional(&app.db).await?;
    // Asked first: a save refused for the address must not have frozen the open invoices already.
    if sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE email = ? AND id != ?)").bind(email).bind(id).fetch_one(&app.db).await? {
        return Err(bad(tr("This email address belongs to another account.")));
    }
    billing::keep_reverse_charge_parties(&app, id, form.vat_id.trim(), &country).await?;
    let saved = sqlx::query("UPDATE users SET name = ?, email = ?, company = ?, address = ?, vat_id = ?, reverse_charge = ?, notes = ?, is_support = ?, buyer_reference = ?, country = ?, invoice_email = coalesce(?, invoice_email) WHERE id = ?")
        .bind(name)
        .bind(email)
        .bind(form.company.trim())
        .bind(form.address.trim())
        .bind(form.vat_id.trim())
        .bind(form.reverse_charge.is_some() && !form.vat_id.trim().is_empty())
        .bind(form.notes.trim())
        .bind(form.is_support.is_some())
        .bind(form.buyer_reference.trim())
        .bind(country)
        .bind(invoice_email)
        .bind(id)
        .execute(&app.db)
        .await;
    match saved {
        Err(e) if e.as_database_error().is_some_and(|d| d.is_unique_violation()) => {
            return Err(bad(tr("This email address belongs to another account.")))
        }
        other => other?,
    };
    // Not for another spelling of the same address: the mailbox is the same.
    if before.is_some_and(|before| !before.eq_ignore_ascii_case(email)) {
        sqlx::query("DELETE FROM password_resets WHERE user_id = ?").bind(id).execute(&app.db).await?;
        // Also without a pending change: the welcome link went to the old (mistyped) address and
        // would confirm the new one for whoever got that mail.
        sqlx::query("UPDATE users SET pending_email = '', verify_hash = '' WHERE id = ?").bind(id).execute(&app.db).await?;
        // And whoever came in through the old address (a reset link in a stranger's mailbox) is out.
        if id != user.id {
            sqlx::query("DELETE FROM sessions WHERE user_id = ?").bind(id).execute(&app.db).await?;
        }
    }
    crate::log(&app.db, Some(user.id), &logf("Client #{} edited", &[&id.to_string()])).await?;
    redirect(&format!("/admin/clients/{id}"))
}

#[derive(Deserialize)]
struct AdminOrder {
    product_id: i64,
    #[serde(default)]
    label: String,
}

/// Orders a product on the client's behalf; they get the invoice like for their own order.
async fn client_order(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>, Form(form): Form<AdminOrder>) -> Page {
    let invoice_id = order_for(&app, &user, id, form.product_id, &form.label, &[]).await?;
    redirect(&format!("/invoices/{invoice_id}"))
}

/// An admin orders a product for a client. Returns the invoice id.
pub async fn order_for(app: &App, admin: &crate::auth::User, client_id: i64, product_id: i64, label: &str, options: &[i64]) -> Result<i64, Error> {
    let product: Product = sqlx::query_as("SELECT * FROM products WHERE id = ? AND active")
        .bind(product_id)
        .fetch_optional(&app.db)
        .await?
        .ok_or(Error::NotFound)?;
    open_account(app, client_id).await?;
    let label = super::client::order_label(&product, label)?;
    let today = billing::today(&app.db).await?;
    let invoice_id = billing::order(app, client_id, product.id, &label, &today, "", options).await.map_err(|e| bad(format!("{e:#}")))?;
    crate::log(&app.db, Some(admin.id), &logf("{} ordered for client #{}", &[&product.name, &client_id.to_string()])).await?;
    Ok(invoice_id)
}

async fn news_list(State(app): State<App>, Admin(user): Admin) -> Page {
    let posts: Vec<(i64, String, String)> = sqlx::query_as("SELECT id, title, created_at FROM news ORDER BY id DESC LIMIT 100").fetch_all(&app.db).await?;
    render(&app, "admin/news.html", Some(&user), context! { posts => Serde(posts) }).await
}

/// The news page with one post in the form, to correct it.
async fn news_edit(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>) -> Page {
    let edit: (i64, String, String) = sqlx::query_as("SELECT id, title, body FROM news WHERE id = ?").bind(id).fetch_optional(&app.db).await?.ok_or(Error::NotFound)?;
    let posts: Vec<(i64, String, String)> = sqlx::query_as("SELECT id, title, created_at FROM news ORDER BY id DESC LIMIT 100").fetch_all(&app.db).await?;
    render(&app, "admin/news.html", Some(&user), context! { posts => Serde(posts), edit => Serde(edit) }).await
}

/// Corrects a post. Its date stays, so clients are not pointed to it as new again.
async fn news_save(State(app): State<App>, Admin(_): Admin, Path(id): Path<i64>, Form(form): Form<NewsForm>) -> Page {
    if form.title.trim().is_empty() || form.body.trim().is_empty() {
        return Err(bad(tr("Subject and message must not be empty.")));
    }
    let done = sqlx::query("UPDATE news SET title = ?, body = ? WHERE id = ?").bind(form.title.trim()).bind(form.body.trim()).bind(id).execute(&app.db).await?;
    if done.rows_affected() == 0 {
        return Err(Error::NotFound);
    }
    redirect("/admin/news")
}

#[derive(Deserialize)]
struct NewsForm {
    title: String,
    body: String,
}

async fn news_new(State(app): State<App>, Admin(_): Admin, Form(form): Form<NewsForm>) -> Page {
    if form.title.trim().is_empty() || form.body.trim().is_empty() {
        return Err(bad(tr("Subject and message must not be empty.")));
    }
    sqlx::query("INSERT INTO news (title, body) VALUES (?, ?)").bind(form.title.trim()).bind(form.body.trim()).execute(&app.db).await?;
    redirect("/admin/news")
}

async fn help_list(State(app): State<App>, Admin(user): Admin) -> Page {
    let articles: Vec<(i64, String, String)> = sqlx::query_as("SELECT id, title, updated_at FROM help ORDER BY title").fetch_all(&app.db).await?;
    render(&app, "admin/help.html", Some(&user), context! { articles => Serde(articles) }).await
}

async fn help_edit(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>) -> Page {
    let article: (i64, String, String) =
        sqlx::query_as("SELECT id, title, body FROM help WHERE id = ?").bind(id).fetch_optional(&app.db).await?.ok_or(Error::NotFound)?;
    render(&app, "admin/help.html", Some(&user), context! { article => Serde(article) }).await
}

/// The title and text of a help article as typed, or the complaint.
fn help_form(form: &NewsForm) -> Result<(&str, &str), Error> {
    let (title, body) = (form.title.trim(), form.body.trim());
    if title.is_empty() || body.is_empty() || title.chars().count() > 150 {
        return Err(bad(tr("An article needs a title of at most 150 characters and a text.")));
    }
    Ok((title, body))
}

async fn help_new(State(app): State<App>, Admin(_): Admin, Form(form): Form<NewsForm>) -> Page {
    let (title, body) = help_form(&form)?;
    sqlx::query("INSERT INTO help (title, body) VALUES (?, ?)").bind(title).bind(body).execute(&app.db).await?;
    redirect("/admin/help")
}

async fn help_save(State(app): State<App>, Admin(_): Admin, Path(id): Path<i64>, Form(form): Form<NewsForm>) -> Page {
    let (title, body) = help_form(&form)?;
    sqlx::query("UPDATE help SET title = ?, body = ?, updated_at = datetime('now') WHERE id = ?").bind(title).bind(body).bind(id).execute(&app.db).await?;
    redirect("/admin/help")
}

async fn help_delete(State(app): State<App>, Admin(_): Admin, Path(id): Path<i64>) -> Page {
    sqlx::query("DELETE FROM help WHERE id = ?").bind(id).execute(&app.db).await?;
    redirect("/admin/help")
}

async fn news_delete(State(app): State<App>, Admin(_): Admin, Path(id): Path<i64>) -> Page {
    sqlx::query("DELETE FROM news WHERE id = ?").bind(id).execute(&app.db).await?;
    redirect("/admin/news")
}

/// Cancellations from the public form, the open ones first; among them those of a known client,
/// so a flood of made-up ones cannot push a real one off the page.
async fn cancellations(State(app): State<App>, Admin(user): Admin, Query(q): Query<ListQuery>) -> Page {
    let page = q.page();
    let mut rows: Vec<(i64, String, String, String, bool, String, String, Option<i64>, bool, String, bool)> = sqlx::query_as(
        "SELECT id, name, email, contract, extraordinary, reason, wanted, user_id, handled, created_at, withdrawal
         FROM cancellations ORDER BY handled, user_id IS NULL, id DESC LIMIT ?1 OFFSET ?2",
    )
    .bind(PAGE_SIZE + 1)
    .bind((page - 1) * PAGE_SIZE)
    .fetch_all(&app.db)
    .await?;
    let has_next = rows.len() as i64 > PAGE_SIZE;
    rows.truncate(PAGE_SIZE as usize);
    render(&app, "admin/cancellations.html", Some(&user), context! { rows => Serde(rows), list => context! { page, has_next, status => "", q => "" } }).await
}

async fn cancellation_done(State(app): State<App>, Admin(_): Admin, Path(id): Path<i64>, Form(form): Form<Switch>) -> Page {
    sqlx::query("UPDATE cancellations SET handled = ? WHERE id = ?").bind(form.on.is_some()).bind(id).execute(&app.db).await?;
    redirect("/admin/cancellations")
}

async fn activity(State(app): State<App>, Admin(user): Admin, Query(q): Query<ListQuery>) -> Page {
    let page = q.page();
    // "#12" finds what happened to invoice or client 12, a name what that admin did.
    let search = q.q.as_deref().unwrap_or_default().trim();
    let mut rows: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT a.at, u.name, a.text FROM activity a LEFT JOIN users u ON u.id = a.user_id
         -- lower() knows A to Z only, so the German capital umlauts are folded by hand.
         WHERE ?1 = '' OR instr(replace(replace(replace(lower(a.text || char(10) || coalesce(u.name, '')), 'Ä', 'ä'), 'Ö', 'ö'), 'Ü', 'ü'), replace(replace(replace(lower(?1), 'Ä', 'ä'), 'Ö', 'ö'), 'Ü', 'ü')) > 0
         ORDER BY a.id DESC LIMIT ?2 OFFSET ?3",
    )
    .bind(search)
    .bind(PAGE_SIZE + 1)
    .bind((page - 1) * PAGE_SIZE)
    .fetch_all(&app.db)
    .await?;
    let has_next = rows.len() as i64 > PAGE_SIZE;
    rows.truncate(PAGE_SIZE as usize);
    let ctx = context! { list => context! { rows => Serde(rows), page, has_next, status => "", q => search } };
    render(&app, "admin/log.html", Some(&user), ctx).await
}

#[derive(Deserialize)]
struct CreditForm {
    amount: String,
    note: String,
    #[serde(default)]
    take: Option<String>,
}

/// Closed accounts take no bookings, orders or edits: nobody is left to use or pay for them.
async fn open_account(app: &App, id: i64) -> Result<(), Error> {
    let closed: bool = sqlx::query_scalar("SELECT password_hash = '' FROM users WHERE id = ?").bind(id).fetch_optional(&app.db).await?.ok_or(Error::NotFound)?;
    if closed { Err(bad(tr("This account is closed."))) } else { Ok(()) }
}

/// Books money the client paid in advance (or takes some back out). Never below zero.
async fn client_credit(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>, Form(form): Form<CreditForm>) -> Page {
    let amount = parse_cents(&form.amount).filter(|a| *a > 0).ok_or_else(|| bad(tr("Please enter the amount like 9.99.")))?;
    let amount = if form.take.is_some() { -amount } else { amount };
    if form.note.trim().is_empty() {
        return Err(bad(tr("The description must not be empty.")));
    }
    open_account(&app, id).await?;
    let booked = sqlx::query(
        "INSERT INTO credits (user_id, amount_cents, note)
         SELECT id, ?1, ?2 FROM users WHERE id = ?3 AND (SELECT coalesce(sum(amount_cents), 0) FROM credits WHERE user_id = ?3) + ?1 >= 0",
    )
    .bind(amount)
    .bind(form.note.trim())
    .bind(id)
    .execute(&app.db)
    .await?;
    if booked.rows_affected() == 0 {
        return Err(bad(tr("The client does not have that much credit.")));
    }
    crate::log(&app.db, Some(user.id), &logf("Credit of client #{} changed by {}", &[&id.to_string(), &i18n::money(&i18n::default(), amount)])).await?;
    redirect(&format!("/admin/clients/{id}"))
}

#[derive(Deserialize)]
struct ManualInvoice {
    description: String,
    amount: String,
}

async fn client_invoice(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>, Form(form): Form<ManualInvoice>) -> Page {
    let amount = parse_cents(&form.amount).ok_or_else(|| bad(tr("Please enter the amount like 9.99.")))?;
    let invoice_id = invoice_for(&app, &user, id, &form.description, amount).await?;
    redirect(&format!("/invoices/{invoice_id}"))
}

/// An admin writes a one-off invoice for a client: the form and the API. Returns the invoice id.
pub async fn invoice_for(app: &App, admin: &crate::auth::User, id: i64, description: &str, amount_cents: i64) -> Result<i64, Error> {
    // The upper limit is the form's (`parse_cents`): far away from what a 64-bit number holds.
    if !(1..=100_000_000_000).contains(&amount_cents) {
        return Err(bad(tr("Please enter the amount like 9.99.")));
    }
    if description.trim().is_empty() {
        return Err(bad(tr("The description must not be empty.")));
    }
    open_account(app, id).await?;
    let today = billing::today(&app.db).await?;
    let invoice_id = billing::manual_invoice(app, id, description.trim(), amount_cents, &today).await?;
    crate::log(&app.db, Some(admin.id), &logf("Invoice #{} written for client #{}", &[&invoice_id.to_string(), &id.to_string()])).await?;
    Ok(invoice_id)
}

/// Module keys a product can use: built-in modules plus every configured HTTP module.
pub fn modules(app: &App, s: &Settings) -> Vec<String> {
    app.plugins
        .provisioners
        .iter()
        .map(|p| p.key().to_owned())
        .filter(|key| key != "http")
        .chain(http::names(s).map(|name| format!("http:{name}")))
        .collect()
}

async fn product_list(State(app): State<App>, Admin(user): Admin) -> Page {
    let products: Vec<Product> = sqlx::query_as("SELECT * FROM products ORDER BY id").fetch_all(&app.db).await?;
    let s = settings::load(&app.db).await?;
    let ctx = context! { products => Serde(products), modules => modules(&app, &s) };
    render(&app, "admin/products.html", Some(&user), ctx).await
}

async fn product_edit(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>) -> Page {
    let product: Product = sqlx::query_as("SELECT * FROM products WHERE id = ?")
        .bind(id)
        .fetch_optional(&app.db)
        .await?
        .ok_or(Error::NotFound)?;
    let s = settings::load(&app.db).await?;
    // Prices go back into the form the way parse_cents reads them, whatever the display language.
    let plain = |cents: i64| format!("{}.{:02}", cents / 100, cents % 100);
    let price = plain(product.price_cents);
    let setup = if product.setup_cents > 0 { plain(product.setup_cents) } else { String::new() };
    let options: Vec<(i64, String, i64, bool)> =
        sqlx::query_as("SELECT id, name, price_cents, active FROM product_options WHERE product_id = ? ORDER BY id").bind(id).fetch_all(&app.db).await?;
    let ctx = context! { product => Serde(product), modules => modules(&app, &s), price, setup, options => Serde(options) };
    render(&app, "admin/product.html", Some(&user), ctx).await
}

#[derive(Deserialize)]
struct OptionForm {
    name: String,
    price: String,
}

async fn option_new(State(app): State<App>, Admin(_): Admin, Path(id): Path<i64>, Form(form): Form<OptionForm>) -> Page {
    let price = parse_cents(&form.price).ok_or_else(|| bad(tr("Please enter the amount like 9.99.")))?;
    if form.name.trim().is_empty() {
        return Err(bad(tr("The name must not be empty.")));
    }
    sqlx::query("INSERT INTO product_options (product_id, name, price_cents) SELECT id, ?, ? FROM products WHERE id = ?")
        .bind(form.name.trim())
        .bind(price)
        .bind(id)
        .execute(&app.db)
        .await?;
    redirect(&format!("/admin/products/{id}"))
}

/// Options are switched off rather than deleted or edited: running services keep what they booked.
async fn option_toggle(State(app): State<App>, Admin(_): Admin, Path((id, option)): Path<(i64, i64)>, Form(form): Form<Switch>) -> Page {
    sqlx::query("UPDATE product_options SET active = ? WHERE id = ? AND product_id = ?").bind(form.on.is_some()).bind(option).bind(id).execute(&app.db).await?;
    redirect(&format!("/admin/products/{id}"))
}

#[derive(Deserialize)]
struct ProductForm {
    name: String,
    description: String,
    price: String,
    cycle: String,
    module: String,
    #[serde(default)]
    config: String,
    #[serde(default)]
    ask: String,
    #[serde(default)]
    setup: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    stock: String,
    active: Option<String>,
    hidden: Option<String>,
}

/// Validates the form and writes the product; `id` None inserts.
async fn save_product(app: &App, actor: i64, id: Option<i64>, form: ProductForm) -> Page {
    let price = parse_cents(&form.price).ok_or_else(|| bad(tr("Please enter the price like 9.99.")))?;
    let setup = if form.setup.trim().is_empty() { Some(0) } else { parse_cents(&form.setup) }
        .ok_or_else(|| bad(tr("Please enter the setup fee like 9.99.")))?;
    if form.name.trim().is_empty() || !billing::CYCLES.contains(&form.cycle.as_str()) {
        return Err(bad(tr("Name or billing cycle is invalid.")));
    }
    let stock: i64 = if form.stock.trim().is_empty() { Some(-1) } else { form.stock.trim().parse().ok().filter(|n| (0..1_000_000).contains(n)) }
        .ok_or_else(|| bad(tr("Stock must be a whole number, or empty for no limit.")))?;
    let s = settings::load(&app.db).await?;
    if !modules(app, &s).contains(&form.module) {
        return Err(bad(tr("Unknown provisioning module.")));
    }
    let config = if form.config.trim().is_empty() { "{}" } else { form.config.trim() };
    if !serde_json::from_str::<serde_json::Value>(config).is_ok_and(|v| v.is_object()) {
        return Err(bad(tr("The module configuration must be a JSON object.")));
    }
    // A service reads its cycle from the product but keeps its own price: with a new cycle the
    // running ones would be billed in the new rhythm at the old price (a yearly 120.00 every month).
    let in_use: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM products p JOIN services s ON s.product_id = p.id WHERE p.id = ? AND p.cycle != ? AND s.status != 'cancelled')",
    )
    .bind(id)
    .bind(&form.cycle)
    .fetch_one(&app.db)
    .await?;
    if in_use {
        return Err(bad(tr("A product with services keeps its billing cycle: they would be billed in the new cycle at their old price. Create a new product for the new cycle and switch this one off for new orders.")));
    }
    // Existing services keep their own price; only new orders and the shop see the change.
    sqlx::query(
        "INSERT INTO products (id, name, description, price_cents, cycle, module, config, active, ask, setup_cents, category, stock, hidden)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT (id) DO UPDATE SET name = ?2, description = ?3, price_cents = ?4, cycle = ?5,
             module = ?6, config = ?7, active = ?8, ask = ?9, setup_cents = ?10, category = ?11, stock = ?12, hidden = ?13",
    )
    .bind(id)
    .bind(form.name.trim())
    .bind(form.description.trim())
    .bind(price)
    .bind(&form.cycle)
    .bind(&form.module)
    .bind(config)
    .bind(id.is_none() || form.active.is_some())
    .bind(form.ask.trim())
    .bind(setup)
    .bind(form.category.trim())
    .bind(stock)
    .bind(form.hidden.is_some())
    .execute(&app.db)
    .await?;
    crate::log(&app.db, Some(actor), &logf("Product {} saved", &[form.name.trim()])).await?;
    redirect("/admin/products")
}

async fn product_save_new(State(app): State<App>, Admin(user): Admin, Form(form): Form<ProductForm>) -> Page {
    save_product(&app, user.id, None, form).await
}

async fn product_save(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>, Form(form): Form<ProductForm>) -> Page {
    save_product(&app, user.id, Some(id), form).await
}

async fn settings_form(State(app): State<App>, Admin(user): Admin) -> Page {
    let s = settings::load(&app.db).await?;
    // Secrets are never sent back to the browser, only whether one is stored.
    let fields: Vec<_> = DEFS
        .iter()
        .map(|d| {
            let secret = d.kind == Kind::Secret;
            context! {
                key => d.key, label => d.label, kind => Serde(d.kind),
                value => if secret { "" } else { s[d.key].as_str() },
                is_set => secret && !s[d.key].is_empty(),
            }
        })
        .collect();
    let webhook_url = format!("{}/gateways/stripe/webhook", app.base_url);
    render(&app, "admin/settings.html", Some(&user), context! { fields, webhook_url, themes => crate::themes() }).await
}

async fn settings_save(State(app): State<App>, Admin(user): Admin, Form(form): Form<HashMap<String, String>>) -> Page {
    if let Some(rate) = form.get("tax_rate") {
        parse_cents(rate).filter(|bp| *bp <= 10_000).ok_or_else(|| bad(tr("Please enter the VAT rate as a number, e.g. 19.")))?;
    }
    if form.get("oss_rates").is_some_and(|rates| settings::oss_rates(rates).is_none()) {
        return Err(bad(tr("Please enter the One-Stop-Shop rates as one country and rate per line, e.g. FR 20.")));
    }
    // shortcut: numbers are prefix + id and not stored, so the prefix is fixed once an invoice
    // exists; store the number on the invoice when someone wants a new prefix per year.
    let current = settings::load(&app.db).await?;
    if form.get("invoice_prefix").is_some_and(|prefix| prefix.trim() != current["invoice_prefix"])
        && sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM invoices)").fetch_one(&app.db).await?
    {
        return Err(bad(tr("The invoice number prefix cannot change any more: the numbers of the invoices already written would change with it.")));
    }
    if form.get("theme").is_some_and(|theme| !theme.trim().is_empty() && crate::theme_dir(theme.trim()).is_none()) {
        return Err(bad(tr("There is no theme of that name. A theme is a folder in the themes directory; its name has letters, digits, - and _ only.")));
    }
    // Checked here, or every later mail run fails on them.
    if form.get("mail_from").is_some_and(|from| !from.is_empty() && from.parse::<lettre::message::Mailbox>().is_err()) {
        return Err(bad(tr("The sender is not a valid address. Write it like Webnoobs <billing@example.com>.")));
    }
    // An empty field keeps the stored secret.
    if form.get("smtp_url").is_some_and(|url| !url.is_empty() && lettre::AsyncSmtpTransport::<lettre::Tokio1Executor>::from_url(url).is_err()) {
        return Err(bad(tr("The SMTP URL is not valid. Write it like smtps://user:password@mail.example.com:465.")));
    }
    // A mistyped account would switch direct debit off without a word.
    if form.get("sepa_iban").is_some_and(|iban| !iban.trim().is_empty() && crate::sepa::iban(iban).is_none()) {
        return Err(bad(tr("The IBAN of the account that collects is not valid. Please check it.")));
    }
    // "30 Tage" or "5 €" would be saved, shown back, and read as "off" without a word.
    for (keys, money) in [(["terminate_days", "ticket_close_days", "mail_keep_days"].as_slice(), false), (["topup_min", "credit_low"].as_slice(), true)] {
        for value in keys.iter().filter_map(|key| form.get(*key)).map(|value| value.trim()).filter(|value| !value.is_empty()) {
            let fine = if money { parse_cents(value).is_some() } else { value.parse::<u32>().is_ok() };
            if !fine {
                return Err(bad(crate::i18n::trf("{} is not a number. Please enter the number alone, without a unit.", &[value])));
            }
        }
    }
    // One address: a list would make every mail to the team fail.
    if form.get("admin_email").is_some_and(|to| !to.trim().is_empty() && to.trim().parse::<lettre::Address>().is_err()) {
        return Err(bad(tr("The team's address is not one valid email address.")));
    }
    settings::save(&app.db, &form).await?;
    crate::i18n::set_theme(crate::theme_dir(settings::load(&app.db).await?["theme"].trim()));
    crate::log(&app.db, Some(user.id), &logf("Settings changed", &[])).await?;
    redirect("/admin/settings")
}

#[derive(Deserialize)]
struct Announcement {
    subject: String,
    body: String,
    #[serde(default)]
    everyone: Option<String>,
}

/// Queues one mail to every client with a running service (or to all clients): maintenance
/// windows, price changes and the like.
async fn email_clients(State(app): State<App>, Admin(user): Admin, Form(form): Form<Announcement>) -> Page {
    let (subject, body) = (form.subject.trim(), form.body.trim());
    if subject.is_empty() || body.is_empty() || subject.contains(['\r', '\n']) {
        return Err(bad(tr("Subject and message must not be empty.")));
    }
    let s = settings::load(&app.db).await?;
    let queued = sqlx::query(
        "INSERT INTO emails (to_addr, subject, body)
         SELECT email, ?1, ?2 FROM users u WHERE NOT is_admin AND password_hash != '' -- '' = closed account
           AND (?3 OR EXISTS (SELECT 1 FROM services WHERE user_id = u.id AND status IN ('active', 'suspended')))",
    )
    .bind(subject)
    .bind(format!("{body}\n\n{}", s["company_name"]))
    .bind(form.everyone.is_some())
    .execute(&app.db)
    .await?;
    crate::log(&app.db, Some(user.id), &logf("Mail to {} clients queued: {}", &[&queued.rows_affected().to_string(), subject])).await?;
    redirect("/admin/emails")
}

/// After the mail server was down or misconfigured: the mails that were given up on get their attempts back.
async fn email_retry(State(app): State<App>, Admin(user): Admin) -> Page {
    let again = sqlx::query("UPDATE emails SET attempts = 0 WHERE sent_at IS NULL AND attempts >= ?").bind(mail::MAX_ATTEMPTS).execute(&app.db).await?;
    crate::log(&app.db, Some(user.id), &logf("Failed mails are tried again: {}", &[&again.rows_affected().to_string()])).await?;
    redirect("/admin/emails")
}

async fn email_list(State(app): State<App>, Admin(user): Admin, Query(q): Query<ListQuery>) -> Page {
    // "Did the client get that mail?": by address or by subject (which carries the invoice number).
    let search = q.q.as_deref().unwrap_or_default().trim();
    let emails: Vec<(String, String, String, Option<String>, i64, Option<String>)> = sqlx::query_as(
        "SELECT to_addr, subject, created_at, sent_at, attempts, last_error FROM emails
         -- lower() knows A to Z only, so the German capital umlauts are folded by hand.
         WHERE ?1 = '' OR instr(replace(replace(replace(lower(to_addr || char(10) || subject), 'Ä', 'ä'), 'Ö', 'ö'), 'Ü', 'ü'), replace(replace(replace(lower(?1), 'Ä', 'ä'), 'Ö', 'ö'), 'Ü', 'ü')) > 0 ORDER BY id DESC LIMIT 100",
    )
    .bind(search)
    .fetch_all(&app.db)
    .await?;
    render(&app, "admin/emails.html", Some(&user), context! { emails => Serde(emails), search }).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn recurring_revenue_spreads_cycles_over_their_months() {
        let app = crate::test_app().await;
        sqlx::query("INSERT INTO users (email, name, password_hash) VALUES ('a@b.c', 'A', 'x')").execute(&app.db).await.unwrap();
        sqlx::query("INSERT INTO products (name, price_cents, cycle, module) VALUES ('M', 1, 'monthly', 'manual'), ('Y', 1, 'yearly', 'manual'), ('Q', 1, 'quarterly', 'manual'), ('O', 1, 'once', 'manual')")
            .execute(&app.db).await.unwrap();
        // Counted: monthly 10.00, yearly 120.00 (10.00 a month), quarterly 9.00 (3.00 a month).
        // Not counted: one-time, suspended, pending, and a service that ends with its period.
        sqlx::query(
            "INSERT INTO services (user_id, product_id, price_cents, status, cancel_at_period_end) VALUES
             (1, 1, 1000, 'active', 0), (1, 2, 12000, 'active', 0), (1, 3, 900, 'active', 0),
             (1, 4, 5000, 'active', 0), (1, 1, 1000, 'suspended', 0), (1, 1, 1000, 'pending', 0), (1, 1, 1000, 'active', 1)",
        )
        .execute(&app.db).await.unwrap();
        assert_eq!(recurring_per_month(&app.db).await.unwrap(), 1000 + 1000 + 300);
    }

    #[tokio::test]
    async fn a_refund_does_not_rewrite_the_month_the_money_came_in() {
        let app = crate::test_app().await;
        sqlx::query("INSERT INTO users (email, name, password_hash) VALUES ('a@b.c', 'A', 'x')").execute(&app.db).await.unwrap();
        let id = billing::manual_invoice(&app, 1, "A", 500, "2026-01-01").await.unwrap();
        billing::mark_paid(&app, id, "bank", None).await.unwrap();
        sqlx::query("UPDATE invoices SET created_at = '2026-01-10 10:00:00', paid_at = '2026-01-15 10:00:00'").execute(&app.db).await.unwrap();
        billing::refund_invoice(&app, id, None).await.unwrap();
        sqlx::query("UPDATE invoices SET created_at = '2026-03-05 10:00:00' WHERE cancels IS NOT NULL").execute(&app.db).await.unwrap();
        let received: Vec<(String, i64)> = months(&app.db).await.unwrap().into_iter().map(|m| (m.0, m.4)).collect();
        assert_eq!(received, [("2026-03".to_string(), -500), ("2026-01".to_string(), 500)]);
    }

    #[test]
    fn statement_lines_match_whole_numbers_only() {
        assert!(mentions("30.12.;kim gmbh;rechnung re-00012;11,90;eur", "re-00012"));
        assert!(!mentions("rechnung re-000123", "re-00012") && !mentions("kd 7re-00012", "00012x"));
        assert!(mentions("betrag 11,90 eur", "11,90") && mentions("\"11.90\"", "11.90"));
        for other in ["111,90", "1.011,90", "11,905", "30.11.90"] {
            assert!(!mentions(other, "11,90") && !mentions(other, "11.90"), "{other}");
        }
        assert!(pays("30.12.2026;Kim GmbH;Rechnung re-00012;+11,90;EUR", "RE-00012", 1190));
        assert!(pays("\"RE-00012\",\"1,234.50\"", "RE-00012", 123450));
        for no in ["Rücklastschrift RE-00012;-11,90", "RE-00012;- 11.90", "RE-00012;−11,90", "RE-00012;12,90", "RE-00013;11,90"] {
            assert!(!pays(no, "RE-00012", 1190), "{no}");
        }
        assert_eq!(amounts("30.12.2026;30.12.;re-00012;1234,50;1234.50;1.234,50;1,234.50;7"), [(123450, false); 4]);
        assert_eq!(amounts("-11,90;− 11.90;11,90-;1.000,05;1.00,05;12,345"), [(1190, true), (1190, true), (1190, true), (100005, false)]);
        // The payer's own words must not pay: one cent sent with the invoice's amount in the purpose,
        // a part payment that names the full amount, a date that looks like the amount.
        for no in ["02.01.2027;Kim;RE-00012 11,90;0,01;EUR", "Teilzahlung RE-00012 über 11,90;5,00", "RE-00012;11,90-", "RE-00012;11,90;S 11,90-"] {
            assert!(!pays(no, "RE-00012", 1190), "{no}");
        }
        assert!(!pays("30.12.;RE-00012;20,00", "RE-00012", 3012) && !pays("RE-00012", "RE-00012", 1190));
        assert!(pays("02.01.2027;Kim;Rechnung RE-00012 über 11,90;11,90;EUR", "RE-00012", 1190), "the same amount twice is fine");
    }
}
