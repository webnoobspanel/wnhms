//! Pages that need no login: shop, login/registration, password reset, gateway webhooks.

use super::{redirect, render, Error, Page, Product};
use crate::auth::{self, Login, MIN_PASSWORD_CHARS};
use crate::i18n::{self, tr};
use crate::{billing, mail, settings, App};
use axum::body::Bytes;
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect};
use axum::routing::{get, post};
use axum::{Form, Router};
use minijinja::{context, value::Serde};
use serde::Deserialize;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/", get(store))
        .route("/login", get(auth_form).post(login_back))
        .route("/register", get(auth_form).post(register_back))
        .route("/logout", post(logout))
        .route("/logout/everywhere", post(logout_everywhere))
        .route("/forgot", get(forgot_form).post(forgot))
        .route("/reset/{token}", get(reset_form).post(reset))
        .route("/verify/{token}", get(verify))
        .route("/cancel", get(cancel_form).post(cancel))
        .route("/withdraw", get(withdraw_form))
        .route("/health", get(health))
        .route("/news", get(news))
        .route("/help", get(help))
        .route("/help/{id}", get(help_article))
        .route("/gateways/{key}/webhook", post(webhook))
}

#[derive(Deserialize)]
struct HelpQuery {
    #[serde(default)]
    q: String,
}

async fn help(State(app): State<App>, headers: HeaderMap, Query(query): Query<HelpQuery>) -> Page {
    let user = auth::current_user(&app, &headers).await?;
    // Every word has to be in the title or the text. instr, not LIKE: % and _ are just letters.
    let words: Vec<String> = query.q.split_whitespace().take(8).map(str::to_lowercase).collect();
    // shortcut: reads every article and takes the first 200; use SQLite's full-text search when there are thousands.
    // Lower case is made here: SQLite's lower() knows A to Z only, so "Änderung" would not be found.
    let all: Vec<(i64, String, String)> = sqlx::query_as("SELECT id, title, body FROM help ORDER BY title").fetch_all(&app.db).await?;
    let articles: Vec<(i64, String)> = all
        .into_iter()
        .filter(|(_, title, body)| {
            let text = format!("{title} {body}").to_lowercase();
            words.iter().all(|w| text.contains(w))
        })
        .take(200)
        .map(|(id, title, _)| (id, title))
        .collect();
    render(&app, "help.html", user.as_ref(), context! { articles => Serde(articles), q => query.q.trim() }).await
}

async fn help_article(State(app): State<App>, headers: HeaderMap, Path(id): Path<i64>) -> Page {
    let user = auth::current_user(&app, &headers).await?;
    let article: (String, String, String) =
        sqlx::query_as("SELECT title, body, updated_at FROM help WHERE id = ?").bind(id).fetch_optional(&app.db).await?.ok_or(Error::NotFound)?;
    render(&app, "help.html", user.as_ref(), context! { article => Serde(article) }).await
}

async fn news(State(app): State<App>, headers: HeaderMap) -> Page {
    let user = auth::current_user(&app, &headers).await?;
    // shortcut: the newest 30, no paging; add it when someone has written more.
    let posts: Vec<(String, String, String)> = sqlx::query_as("SELECT title, body, created_at FROM news ORDER BY id DESC LIMIT 30").fetch_all(&app.db).await?;
    render(&app, "news.html", user.as_ref(), context! { posts => Serde(posts) }).await
}

/// For uptime monitors: 200 while the database answers.
async fn health(State(app): State<App>) -> Result<String, Error> {
    sqlx::query("SELECT 1").execute(&app.db).await?;
    Ok(crate::health())
}

async fn cancel_form(State(app): State<App>, headers: HeaderMap) -> Page {
    let user = auth::current_user(&app, &headers).await?;
    render(&app, "cancel.html", user.as_ref(), context! {}).await
}

/// The same form, worded for a withdrawal; it posts to /cancel with `withdrawal=1`.
async fn withdraw_form(State(app): State<App>, headers: HeaderMap) -> Page {
    let user = auth::current_user(&app, &headers).await?;
    render(&app, "cancel.html", user.as_ref(), context! { withdrawal => true }).await
}

#[derive(Deserialize)]
struct Cancellation {
    name: String,
    email: String,
    contract: String,
    #[serde(default)]
    extraordinary: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    wanted: String,
    /// "1": a withdrawal from the contract instead of a cancellation.
    #[serde(default)]
    withdrawal: String,
    /// The hidden field; only programs fill it in.
    #[serde(default)]
    hp_note: String,
}

/// The form is public, so a stranger must not be able to use it to send mail to the world or to
/// bury one address or the team in mail. Past these limits per hour a cancellation is still
/// recorded and shown to the team, but no longer mailed.
const MAILS_FOR_STRANGERS_PER_HOUR: i64 = 20;
const CONFIRMATIONS_PER_ADDRESS_PER_HOUR: i64 = 3;
/// Far more than any real hour brings; past it the form refuses, so a flood cannot fill the database.
const CANCELLATIONS_PER_HOUR: i64 = 500;

/// Takes a cancellation from anyone, without login: records it, confirms it by mail with date and
/// time, and tells the team. Whether the sender really is the client is for the team to check.
async fn cancel(State(app): State<App>, headers: HeaderMap, Form(form): Form<Cancellation>) -> Page {
    let user = auth::current_user(&app, &headers).await?;
    let short = |text: &str, max: usize| text.trim().chars().filter(|c| !c.is_control() || *c == '\n').take(max).collect::<String>();
    let (name, email, contract, reason) = (short(&form.name, 100).replace('\n', " "), form.email.trim(), short(&form.contract, 300), short(&form.reason, 1000));
    if name.is_empty() || contract.is_empty() || !super::email_ok(email) {
        return Err(super::bad(tr("Please enter your name, a valid email address and the contract you want to cancel.")));
    }
    if !form.hp_note.is_empty() {
        return Err(super::bad(tr("Please leave the hidden field empty.")));
    }
    let withdrawal = form.withdrawal == "1";
    let extraordinary = form.extraordinary == "1" && !withdrawal;
    let s = settings::load(&app.db).await?;
    let flood: bool = sqlx::query_scalar("SELECT count(*) >= ? FROM cancellations WHERE created_at > datetime('now', '-1 hour')")
        .bind(CANCELLATIONS_PER_HOUR)
        .fetch_one(&app.db)
        .await?;
    if flood {
        return Err(super::bad(tr("The cancellation form is overloaded at the moment. Please send us your cancellation by email or letter.")));
    }
    let mut tx = app.tx().await?;
    // An unreadable date counts as "as soon as possible": the cancellation itself must not fail on it.
    let wanted: String = sqlx::query_scalar("SELECT coalesce(CASE WHEN date(?1) = ?1 THEN ?1 END, '')").bind(form.wanted.trim()).fetch_one(&mut *tx).await?;
    let client: Option<i64> = sqlx::query_scalar("SELECT id FROM users WHERE email = ?").bind(email).fetch_optional(&mut *tx).await?;
    let (id, received): (i64, String) = sqlx::query_as(
        "INSERT INTO cancellations (name, email, contract, extraordinary, reason, wanted, user_id, withdrawal) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         RETURNING id, created_at",
    )
    .bind(&name)
    .bind(email)
    .bind(&contract)
    .bind(extraordinary)
    .bind(&reason)
    .bind(&wanted)
    .bind(client)
    .bind(withdrawal)
    .fetch_one(&mut *tx)
    .await?;
    let number = id.to_string();
    let who = [number.as_str(), name.as_str()];
    let subject = if withdrawal { crate::logf("Withdrawal #{} received from {}", &who) } else { crate::logf("Cancellation #{} received from {}", &who) };
    let for_team = format!("{contract}\n\n{reason}\n\n{}/admin/cancellations", app.base_url);
    let ctx = context! { name, contract, extraordinary, reason, wanted, received, email, withdrawal };
    let (strangers, same): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE user_id IS NULL), count(*) FILTER (WHERE lower(email) = lower(?)) FROM cancellations WHERE created_at > datetime('now', '-1 hour')",
    )
    .bind(email)
    .fetch_one(&mut *tx)
    .await?;
    let calm = client.is_some() || strangers <= MAILS_FOR_STRANGERS_PER_HOUR;
    if calm && same <= CONFIRMATIONS_PER_ADDRESS_PER_HOUR {
        mail::send(&mut *tx, &app, &s, mail::To::Addr(email), &i18n::current(), "cancellation_received", ctx.clone()).await?;
    }
    if calm && same <= CONFIRMATIONS_PER_ADDRESS_PER_HOUR && !s["admin_email"].is_empty() {
        mail::queue(&mut *tx, &s["admin_email"], &subject, &for_team).await?;
    }
    crate::log(&mut *tx, client, &subject).await?;
    tx.commit().await?;
    render(&app, "cancel.html", user.as_ref(), context! { done => ctx }).await
}

async fn store(State(app): State<App>, headers: HeaderMap) -> Page {
    let user = auth::current_user(&app, &headers).await?;
    let products: Vec<Product> = sqlx::query_as("SELECT * FROM products WHERE active AND NOT hidden ORDER BY category, price_cents")
        .fetch_all(&app.db)
        .await?;
    let small_business = settings::small_business(&settings::load(&app.db).await?);
    // A fresh installation: whoever opens it first reads how to get into the admin area.
    let no_admin: bool = sqlx::query_scalar("SELECT NOT EXISTS (SELECT 1 FROM users WHERE is_admin)").fetch_one(&app.db).await?;
    render(&app, "store.html", user.as_ref(), context! { products => Serde(products), small_business, no_admin }).await
}

#[derive(Deserialize)]
struct Credentials {
    email: String,
    password: String,
    #[serde(default)]
    name: String,
    /// Authenticator code, for accounts with two-factor login.
    #[serde(default)]
    code: String,
    /// The hidden field on the registration form; only programs fill it in.
    #[serde(default)]
    hp_note: String,
}

async fn auth_form(State(app): State<App>, req: Request) -> Page {
    render(&app, "auth.html", None, context! { register => req.uri().path() == "/register" }).await
}

async fn auth_error(app: &App, register: bool, form: &Credentials, error: &str) -> Page {
    let ctx = context! { register, error, email => form.email.as_str(), name => form.name.as_str() };
    render(app, "auth.html", None, ctx).await
}

fn logged_in(cookie: String) -> Page {
    Ok(([(header::SET_COOKIE, cookie)], Redirect::to("/dashboard")).into_response())
}

async fn register(State(app): State<App>, Form(form): Form<Credentials>) -> Page {
    let (email, name) = (form.email.trim(), form.name.trim());
    if !super::email_ok(email) || !super::name_ok(name) {
        return auth_error(&app, true, &form, &tr("Please enter your name and a valid email address.")).await;
    }
    if form.password.chars().count() < MIN_PASSWORD_CHARS {
        return auth_error(&app, true, &form, &tr("The password needs at least 10 characters.")).await;
    }
    // shortcut: a hidden field is all that keeps programs out; put a rate limit in the reverse
    // proxy (docs/deploy.md) or add a captcha plugin once bots get past it.
    if !form.hp_note.is_empty() {
        return auth_error(&app, true, &form, &tr("Please leave the hidden field empty.")).await;
    }
    // As where an address is changed later: nothing no mail server would take.
    if email.len() > 254 || email.chars().any(char::is_whitespace) {
        return auth_error(&app, true, &form, &tr("Please enter your name and a valid email address.")).await;
    }
    let lang = i18n::current();
    let inserted = sqlx::query("INSERT INTO users (email, name, password_hash, lang) VALUES (?, ?, ?, ?)")
        .bind(email)
        .bind(name)
        .bind(auth::hash_password(&form.password)?)
        .bind(&lang)
        .execute(&app.db)
        .await;
    match inserted {
        Ok(done) => {
            auth::send_verification(&app, done.last_insert_rowid()).await?;
            seen(&app, done.last_insert_rowid()).await?;
            logged_in(auth::login(&app, done.last_insert_rowid()).await?)
        }
        Err(e) if e.as_database_error().is_some_and(|d| d.is_unique_violation()) => {
            auth_error(&app, true, &form, &tr("This email address is already registered.")).await
        }
        Err(e) => Err(e.into()),
    }
}

/// Notes that the account's owner signed up or logged in just now. For the team: an account nobody
/// has used for a year reads differently from one used yesterday. An admin looking in as the
/// client does not count.
async fn seen(app: &App, user_id: i64) -> Result<(), Error> {
    sqlx::query("UPDATE users SET last_login_at = datetime('now') WHERE id = ?").bind(user_id).execute(&app.db).await?;
    Ok(())
}

async fn login(State(app): State<App>, Form(form): Form<Credentials>) -> Page {
    match auth::check_login(&app, form.email.trim(), &form.password, &form.code).await? {
        Login::Ok(id) => {
            seen(&app, id).await?;
            logged_in(auth::login(&app, id).await?)
        }
        Login::NeedCode => {
            auth_error(&app, false, &form, &tr("Please enter the current 6-digit code from your authenticator app.")).await
        }
        Login::Wrong => auth_error(&app, false, &form, &tr("Email or password is wrong.")).await,
        Login::Throttled => {
            auth_error(&app, false, &form, &tr("Too many failed attempts. Please try again in 15 minutes.")).await
        }
    }
}

/// Logs in; whoever was sent here from a page that needs a login goes back to that page.
async fn login_back(state: State<App>, headers: HeaderMap, form: Form<Credentials>) -> Page {
    back(&headers, login(state, form).await?)
}

/// The same for a new account: "Order" in the shop, sign up, and the order form is there.
async fn register_back(state: State<App>, headers: HeaderMap, form: Form<Credentials>) -> Page {
    back(&headers, register(state, form).await?)
}

fn back(headers: &HeaderMap, mut page: axum::response::Response) -> Page {
    let cookies = headers.get(header::COOKIE).and_then(|c| c.to_str().ok()).unwrap_or("");
    let wanted = cookies.split("; ").find_map(|c| c.strip_prefix("next=")).filter(|n| super::next_ok(n));
    if let Some(next) = wanted
        && page.headers().get(header::LOCATION).is_some_and(|to| to == "/dashboard")
    {
        page.headers_mut().insert(header::LOCATION, next.parse()?);
        page.headers_mut().append(header::SET_COOKIE, "next=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0".parse()?);
    }
    Ok(page)
}

async fn logout(State(app): State<App>, headers: HeaderMap) -> Page {
    let cookie = auth::logout(&app, &headers).await?;
    Ok(([(header::SET_COOKIE, cookie)], Redirect::to("/")).into_response())
}

/// For a lost phone or a login on someone else's computer: ends every session of the account,
/// this one included.
async fn logout_everywhere(State(app): State<App>, user: auth::User, headers: HeaderMap) -> Page {
    sqlx::query("DELETE FROM sessions WHERE user_id = ?").bind(user.id).execute(&app.db).await?;
    let cookie = auth::logout(&app, &headers).await?;
    Ok(([(header::SET_COOKIE, cookie)], Redirect::to("/login")).into_response())
}

/// The link from the welcome mail.
async fn verify(State(app): State<App>, headers: HeaderMap, Path(token): Path<String>) -> Page {
    let session = auth::current_user(&app, &headers).await?.map(|user| user.id);
    if auth::verify_email(&app, &token, session).await? {
        redirect("/dashboard")
    } else {
        Err(super::bad(tr("This link is invalid or has expired. A link that changes your address works while you are logged in: log in, then open it again.")))
    }
}

#[derive(Deserialize)]
struct Forgot {
    email: String,
}

async fn forgot_form(State(app): State<App>) -> Page {
    render(&app, "forgot.html", None, context! {}).await
}

async fn forgot(State(app): State<App>, Form(form): Form<Forgot>) -> Page {
    auth::request_reset(&app, form.email.trim()).await?;
    // Same answer whether or not the address exists, so the form can't be used to find accounts.
    render(&app, "forgot.html", None, context! { sent => true }).await
}

#[derive(Deserialize)]
struct NewPassword {
    password: String,
}

async fn reset_form(State(app): State<App>, Path(token): Path<String>) -> Page {
    let valid = auth::reset_token_valid(&app, &token).await?;
    render(&app, "reset.html", None, context! { valid }).await
}

async fn reset(State(app): State<App>, Path(token): Path<String>, Form(form): Form<NewPassword>) -> Page {
    if form.password.chars().count() < MIN_PASSWORD_CHARS {
        let ctx = context! { valid => true, error => tr("The password needs at least 10 characters.") };
        return render(&app, "reset.html", None, ctx).await;
    }
    if auth::reset_password(&app, &token, &form.password).await? {
        redirect("/login")
    } else {
        render(&app, "reset.html", None, context! { valid => false }).await
    }
}

/// Payment notifications from gateways. The gateway plugin authenticates the request.
async fn webhook(State(app): State<App>, Path(key): Path<String>, headers: HeaderMap, body: Bytes) -> Result<StatusCode, Error> {
    let s = settings::load(&app.db).await?;
    let gateway = app.plugins.gateway(&key).filter(|g| g.enabled(&s)).ok_or(Error::NotFound)?;
    let payment = match gateway.webhook(&s, &headers, &body).await {
        Ok(Some(payment)) => payment,
        Ok(None) => return Ok(StatusCode::OK),
        Err(e) => {
            eprintln!("webhook {key} rejected: {e:#}");
            return Ok(StatusCode::BAD_REQUEST);
        }
    };
    let found: Option<(i64, String, bool, String, String)> =
        sqlx::query_as("SELECT total_cents, status, paid_at IS NOT NULL, coalesce(gateway, ''), payment_ref FROM invoices WHERE id = ?")
        .bind(payment.invoice_id)
        .fetch_optional(&app.db)
        .await?;
    let total = found.as_ref().map(|f| f.0);
    // Paid already, another way (credit, a bank transfer, the other gateway in a second tab): the
    // client has paid twice. The same gateway reporting again is its own event repeated, unless
    // it names another payment than the one on record (two checkout pages, both paid).
    let another = |known: &str| payment.reference.as_deref().is_some_and(|new| !new.is_empty() && !known.is_empty() && new != known);
    let twice = matches!(&found, Some((_, status, _, paid_by, known)) if status == "paid" && (*paid_by != key || another(known)));
    if (twice || matches!(&found, Some((_, status, was_paid, paid_by, known)) if status == "cancelled" && (!was_paid || *paid_by != key || another(known)))) && total == Some(payment.amount_cents) {
        // Paid after the order expired or was cancelled: nothing here can take the money, so a
        // human has to. (A refunded invoice is cancelled too, but was paid: the events of that
        // payment are old news. Another payment for it, from a second checkout page, is not.)
        #[rustfmt::skip] // the i18n test needs the key right behind the opening parenthesis
        let note = if twice {
            crate::logf("{} reported a payment for invoice #{}, which is already marked as paid another way. If that was not this same payment, the money has arrived twice: send this one back.", &[&key, &payment.invoice_id.to_string()])
        } else {
            crate::logf("{} reported a payment for invoice #{}, which is cancelled. Unless this is a payment you have sent back already, the money has arrived but nothing was booked: send it back or write a new invoice.", &[&key, &payment.invoice_id.to_string()])
        };
        // Gateways send an event again until they get an answer, so the team is told once.
        // shortcut: a real second payment for the same cancelled invoice stays silent, key the note by the gateway's event id once payments carry one
        let told: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM activity WHERE text = ?)").bind(&note).fetch_one(&app.db).await?;
        if !told {
            eprintln!("{note}");
            crate::log(&app.db, None, &note).await?;
            if !s["admin_email"].is_empty() {
                mail::queue(&app.db, &s["admin_email"], &crate::logf("Payment does not match invoice", &[]), &note).await?;
            }
        }
    } else if total == Some(payment.amount_cents) {
        billing::mark_paid(&app, payment.invoice_id, &key, None).await?;
        // Kept for a refund; only if it was this gateway that paid the invoice.
        if let Some(reference) = &payment.reference {
            sqlx::query("UPDATE invoices SET payment_ref = ? WHERE id = ? AND gateway = ? AND payment_ref = ''")
                .bind(reference)
                .bind(payment.invoice_id)
                .bind(&key)
                .execute(&app.db)
                .await?;
        }
        // The client saved the payment method: later invoices are charged to it on their due date.
        if let Some(customer) = &payment.customer {
            // Later ones only: what is overdue by now was never announced as charged on its due
            // date, and the client chose to pay this invoice, not those.
            sqlx::query("UPDATE invoices SET charge_tried = 1 WHERE status = 'unpaid' AND due_date < date('now', 'localtime') AND user_id = (SELECT user_id FROM invoices WHERE id = ?)")
                .bind(payment.invoice_id)
                .execute(&app.db)
                .await?;
            sqlx::query("UPDATE users SET pay_gateway = ?, pay_customer = ? WHERE id = (SELECT user_id FROM invoices WHERE id = ?)")
                .bind(&key)
                .bind(customer)
                .bind(payment.invoice_id)
                .execute(&app.db)
                .await?;
        }
    } else {
        // Answer 200 so the gateway stops retrying; a human has to look at this one.
        let args = [&key, &payment.amount_cents.to_string(), &payment.invoice_id.to_string(), &total.map_or("?".into(), |t| t.to_string())];
        #[rustfmt::skip] // the i18n test needs the key right behind the opening parenthesis
        let note = crate::logf("{} reported a payment of {} cents for invoice #{}, but the invoice total is {} cents. Not marked as paid.", &args.map(String::as_str));
        eprintln!("{note}");
        crate::log(&app.db, None, &note).await?;
        if !s["admin_email"].is_empty() {
            let subject = crate::logf("Payment does not match invoice", &[]);
            mail::queue(&app.db, &s["admin_email"], &subject, &note).await?;
        }
    }
    Ok(StatusCode::OK)
}
