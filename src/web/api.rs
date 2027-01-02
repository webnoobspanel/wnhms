//! The JSON API for automation, under /api/v1. Authenticated with `Authorization: Bearer <token>`;
//! tokens are made in the admin area and act as the admin who made them. See docs/api.md.

use super::{invoices, list, Error, ListQuery, Product, Service, Ticket, SERVICES, TICKETS};
use crate::auth::User;
use crate::plugins::Action;
use crate::{billing, settings, sha256_hex, App};
use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::{header, request::Parts, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/clients", get(clients).post(new_client))
        .route("/api/v1/products", get(products))
        .route("/api/v1/clients/{id}", get(client))
        .route("/api/v1/services", get(services))
        .route("/api/v1/services/{id}", get(service))
        .route("/api/v1/invoices", get(invoice_list))
        .route("/api/v1/tickets", get(tickets).post(new_ticket))
        .route("/api/v1/tickets/{id}", get(ticket))
        .route("/api/v1/tickets/{id}/reply", post(ticket_reply))
        .route("/api/v1/orders", post(order))
        .route("/api/v1/clients/{id}/credit", get(client_credit_get).post(client_credit))
        .route("/api/v1/invoices/{id}/paid", post(invoice_paid))
        .route("/api/v1/invoices/{id}", get(invoice))
        .route("/api/v1/invoices/{id}/cancel", post(invoice_cancel))
        .route("/api/v1/invoices", post(invoice_new))
        .route("/api/v1/invoices/{id}/refund", post(invoice_refund))
        .route("/api/v1/invoices/{id}/refund-part", post(invoice_refund_part))
        .route("/api/v1/services/{id}/{action}", post(service_action))
}

/// Errors as `{"error": "..."}` with the matching status.
pub struct ApiError(StatusCode, String);

impl<E: Into<Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        match e.into() {
            Error::Bad(msg) => Self(StatusCode::BAD_REQUEST, msg),
            Error::NotFound => Self(StatusCode::NOT_FOUND, "not found".into()),
            Error::Forbidden | Error::Login(_) => Self(StatusCode::FORBIDDEN, "access denied".into()),
            Error::Internal(e) => {
                eprintln!("api error: {e:#}");
                Self(StatusCode::INTERNAL_SERVER_ERROR, "internal error".into())
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

type Api = Result<Json<Value>, ApiError>;

/// What the framework refuses before a handler sees it (a body that is no JSON, a page that is
/// no number) comes as plain text, a method an address does not take as nothing at all;
/// docs/api.md promises JSON for every error.
async fn json_errors(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let res = next.run(req).await;
    let plain = res.headers().get(axum::http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_none_or(|t| t.starts_with("text/plain"));
    if !plain || !(res.status().is_client_error() || res.status().is_server_error()) {
        return res;
    }
    let status = res.status();
    let text = axum::body::to_bytes(res.into_body(), 64 * 1024).await.map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    let text = if text.is_empty() { status.canonical_reason().unwrap_or("error").to_lowercase() } else { text };
    ApiError(status, text).into_response()
}

/// An address the API does not have. Like every other one it answers only with a token.
async fn unknown(_: Token) -> ApiError {
    ApiError(StatusCode::NOT_FOUND, "not found".into())
}

/// The API's routes with its promise about errors kept for all of them.
pub fn routes_json() -> Router<App> {
    routes().route("/api/{*rest}", axum::routing::any(unknown)).layer(axum::middleware::from_fn(json_errors))
}

fn ok(value: impl serde::Serialize) -> Api {
    Ok(Json(serde_json::to_value(value).map_err(anyhow::Error::from)?))
}

/// The admin a valid bearer token belongs to.
struct Token(User);

/// Whether the request's token may only read. Such a token is for statistics and monitoring: it
/// gets no service logins, which would let its holder change the clients' sites.
#[derive(Clone, Copy)]
struct ReadOnly(bool);

impl FromRequestParts<App> for Token {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, ApiError> {
        let denied = || ApiError(StatusCode::UNAUTHORIZED, "missing or invalid bearer token".into());
        let token = parts.headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
        let user: Option<User> = sqlx::query_as(
            "UPDATE api_tokens SET last_used_at = datetime('now') WHERE token_hash = ?
               AND (SELECT is_admin FROM users WHERE id = api_tokens.user_id)
             RETURNING user_id AS id, (SELECT email FROM users WHERE id = user_id) AS email,
                       (SELECT name FROM users WHERE id = user_id) AS name, 1 AS is_admin, 0 AS is_support",
        )
        .bind(sha256_hex(token.ok_or_else(denied)?))
        .fetch_optional(&app.db)
        .await
        .map_err(Error::from)?;
        let user = user.ok_or_else(denied)?;
        let read_only: bool = sqlx::query_scalar("SELECT read_only FROM api_tokens WHERE token_hash = ?")
            .bind(sha256_hex(token.unwrap_or_default()))
            .fetch_one(&app.db)
            .await
            .map_err(Error::from)?;
        // HEAD is answered by the GET routes and changes nothing either.
        if read_only && !matches!(parts.method, axum::http::Method::GET | axum::http::Method::HEAD) {
            return Err(ApiError(StatusCode::FORBIDDEN, "this token may only read".into()));
        }
        parts.extensions.insert(ReadOnly(read_only));
        Ok(Token(user))
    }
}

async fn clients(State(app): State<App>, _: Token, Query(q): Query<ListQuery>) -> Api {
    let (rows, has_next) = super::admin::client_rows(&app.db, q.page(), q.q.as_deref().unwrap_or_default().trim()).await?;
    ok(json!({ "rows": rows, "page": q.page(), "has_next": has_next }))
}

async fn products(State(app): State<App>, _: Token) -> Api {
    let rows: Vec<Product> = sqlx::query_as("SELECT * FROM products ORDER BY id").fetch_all(&app.db).await?;
    ok(json!({ "rows": rows }))
}

/// One client as in the list, plus the credit they have: what a system needs after an event
/// that only names the client.
async fn client(State(app): State<App>, _: Token, Path(id): Path<i64>) -> Api {
    // All columns, so this keeps working when the list gains one; only the struct's fields go out.
    let row: super::admin::Client = sqlx::query_as("SELECT * FROM users WHERE id = ?").bind(id).fetch_optional(&app.db).await?.ok_or(Error::NotFound)?;
    let credit: i64 = sqlx::query_scalar("SELECT coalesce(sum(amount_cents), 0) FROM credits WHERE user_id = ?").bind(id).fetch_one(&app.db).await?;
    let mut out = serde_json::to_value(row).map_err(anyhow::Error::from)?;
    out["credit_cents"] = json!(credit);
    ok(out)
}

async fn services(State(app): State<App>, _: Token, axum::Extension(read_only): axum::Extension<ReadOnly>, Query(q): Query<ListQuery>) -> Api {
    let mut out = serde_json::to_value(list::<Service>(&app.db, SERVICES, q.client, &q).await?).map_err(anyhow::Error::from)?;
    for row in out["rows"].as_array_mut().into_iter().flatten() {
        without_logins(row, read_only);
    }
    Ok(Json(out))
}

/// A service's `data` holds its logins (SFTP, database, mailbox passwords).
fn without_logins(service: &mut Value, ReadOnly(read_only): ReadOnly) {
    if read_only {
        service["data"] = json!("{}");
    }
}

/// One service as in the list: what a system needs after an event that only names the service.
async fn service(State(app): State<App>, _: Token, axum::Extension(read_only): axum::Extension<ReadOnly>, Path(id): Path<i64>) -> Api {
    // The list's own query with its filters off, so both always give the same fields.
    let row: Service = sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT * FROM ({SERVICES}) WHERE id = ?6")))
        .bind(None::<i64>)
        .bind(None::<String>)
        .bind(-1)
        .bind(0)
        .bind(None::<String>)
        .bind(id)
        .fetch_optional(&app.db)
        .await?
        .ok_or(Error::NotFound)?;
    let mut out = serde_json::to_value(row).map_err(anyhow::Error::from)?;
    without_logins(&mut out, read_only);
    ok(out)
}

async fn invoice_list(State(app): State<App>, _: Token, Query(q): Query<ListQuery>) -> Api {
    let s = settings::load(&app.db).await?;
    ok(invoices(&app.db, &s, q.client, &q).await?)
}

#[derive(Deserialize)]
struct NewTicket {
    client_id: i64,
    subject: String,
    message: String,
}

/// Opens a ticket with a client, who gets it by mail: for monitoring, or a notice about their server.
async fn new_ticket(State(app): State<App>, Token(user): Token, Json(form): Json<NewTicket>) -> Api {
    let ticket = super::admin::ticket_for(&app, &user, form.client_id, &form.subject, &form.message).await?;
    ok(json!({ "ticket_id": ticket }))
}

/// One ticket with what was written in it, which the list leaves out.
async fn ticket(State(app): State<App>, _: Token, Path(id): Path<i64>) -> Api {
    let head: Option<(i64, String, String, String)> =
        sqlx::query_as("SELECT t.user_id, u.email, t.subject, t.status FROM tickets t JOIN users u ON u.id = t.user_id WHERE t.id = ?").bind(id).fetch_optional(&app.db).await?;
    let (user_id, email, subject, status) = head.ok_or(Error::NotFound)?;
    // A file is named, not sent: it can be megabytes, and the ticket page hands it out.
    let messages: Vec<(i64, i64, String, String, String, bool)> =
        sqlx::query_as("SELECT id, user_id, body, file_name, created_at, internal FROM ticket_messages WHERE ticket_id = ? ORDER BY id").bind(id).fetch_all(&app.db).await?;
    let messages: Vec<Value> = messages
        .into_iter()
        // `internal`: a note among staff that the client never saw; a program must not take it for an answer.
        .map(|(id, author, body, file_name, created_at, internal)| json!({ "id": id, "user_id": author, "from_client": author == user_id, "internal": internal, "body": body, "file_name": file_name, "created_at": created_at }))
        .collect();
    ok(json!({ "id": id, "user_id": user_id, "email": email, "subject": subject, "status": status, "messages": messages }))
}

#[derive(Deserialize)]
struct Reply {
    message: String,
    #[serde(default)]
    close: bool,
}

/// Answers a ticket, and the client gets it by mail: "the disk has room again", and closed.
async fn ticket_reply(State(app): State<App>, Token(user): Token, Path(id): Path<i64>, Json(form): Json<Reply>) -> Api {
    super::client::reply_for(&app, &user, id, &form.message, form.close).await?;
    let status: String = sqlx::query_scalar("SELECT status FROM tickets WHERE id = ?").bind(id).fetch_one(&app.db).await?;
    ok(json!({ "ticket_id": id, "status": status }))
}

async fn tickets(State(app): State<App>, _: Token, Query(q): Query<ListQuery>) -> Api {
    ok(list::<Ticket>(&app.db, TICKETS, q.client, &q).await?)
}

#[derive(Deserialize)]
struct NewClient {
    name: String,
    email: String,
    #[serde(default)]
    company: String,
    #[serde(default)]
    address: String,
    #[serde(default)]
    vat_id: String,
    #[serde(default)]
    country: String,
    #[serde(default)]
    lang: String,
}

/// Creates a client, for a sign-up form on your own site or a move from another system. Like an
/// imported client it has no password: the client sets one through "forgot password", which
/// also proves the address is theirs.
async fn new_client(State(app): State<App>, Token(user): Token, Json(form): Json<NewClient>) -> Api {
    let (name, email) = (form.name.trim(), form.email.trim());
    if !super::email_ok(email) || name.is_empty() {
        return Err(super::bad("a client needs a name and an email address").into());
    }
    // The name is printed on invoices and in mail headers: the same limits as in the sign-up form.
    if name.chars().count() > 100 || name.chars().any(char::is_control) {
        return Err(super::bad("the name must be one line of at most 100 characters").into());
    }
    if !super::details_ok(form.company.trim(), form.address.trim(), form.vat_id.trim()) {
        return Err(super::bad("company, address or VAT ID are too long or have characters that are not allowed").into());
    }
    let country = crate::einvoice::country(&form.country).ok_or_else(|| super::bad("the country must be a two-letter code such as AT"))?;
    if !form.lang.is_empty() && !crate::i18n::supported(&form.lang) {
        return Err(super::bad("unknown language").into());
    }
    let id: Option<i64> = sqlx::query_scalar(
        "INSERT INTO users (email, name, company, address, vat_id, lang, country, password_hash, email_verified)
         VALUES (?, ?, ?, ?, ?, ?, ?, 'api', 1) ON CONFLICT (email) DO NOTHING RETURNING id",
    )
    .bind(email)
    .bind(name)
    .bind(form.company.trim())
    .bind(form.address.trim())
    .bind(form.vat_id.trim())
    .bind(&form.lang)
    .bind(country)
    .fetch_optional(&app.db)
    .await?;
    let id = id.ok_or_else(|| super::bad("this email address is already registered"))?;
    crate::log(&app.db, Some(user.id), &crate::logf("Client #{} created through the API", &[&id.to_string()])).await?;
    ok(json!({ "client_id": id }))
}

#[derive(Deserialize)]
struct NewOrder {
    client_id: i64,
    product_id: i64,
    #[serde(default)]
    label: String,
    /// Ids of product options to book.
    #[serde(default)]
    options: Vec<i64>,
}

async fn order(State(app): State<App>, Token(user): Token, Json(form): Json<NewOrder>) -> Api {
    let invoice_id = super::admin::order_for(&app, &user, form.client_id, form.product_id, &form.label, &form.options).await?;
    ok(json!({ "invoice_id": invoice_id }))
}

#[derive(Deserialize)]
struct Credit {
    /// Negative takes credit back out.
    cents: i64,
    note: String,
}

/// What a client has left, so a payment system can ask before it takes credit out.
async fn client_credit_get(State(app): State<App>, _: Token, Path(id): Path<i64>) -> Api {
    sqlx::query_scalar::<_, i64>("SELECT id FROM users WHERE id = ?").bind(id).fetch_optional(&app.db).await?.ok_or(Error::NotFound)?;
    ok(json!({ "client_id": id, "credit_cents": billing::credit_balance(&app.db, id).await? }))
}

/// Books money a client paid in advance, for a payment system of your own. Never below zero.
async fn client_credit(State(app): State<App>, Token(user): Token, Path(id): Path<i64>, Json(form): Json<Credit>) -> Api {
    // The limit keeps sums far away from what a 64-bit number holds.
    if form.cents == 0 || form.cents.unsigned_abs() > 100_000_000 || form.note.trim().is_empty() {
        return Err(super::bad("cents must not be 0 nor beyond 100000000 (a million), and note must not be empty").into());
    }
    let closed: bool = sqlx::query_scalar("SELECT password_hash = '' FROM users WHERE id = ?").bind(id).fetch_optional(&app.db).await?.ok_or(Error::NotFound)?;
    if closed {
        // Nobody can log in to a closed account, so the credit could never be used.
        return Err(super::bad("this account is closed").into());
    }
    // One statement checks and books, so two requests at once cannot take the balance below zero.
    let booked = sqlx::query(
        "INSERT INTO credits (user_id, amount_cents, note)
         SELECT ?3, ?1, ?2 WHERE (SELECT coalesce(sum(amount_cents), 0) FROM credits WHERE user_id = ?3) + ?1 >= 0",
    )
    .bind(form.cents)
    .bind(form.note.trim())
    .bind(id)
    .execute(&app.db)
    .await?;
    if booked.rows_affected() == 0 {
        return Err(super::bad("the client does not have that much credit").into());
    }
    crate::log(&app.db, Some(user.id), &crate::logf("Credit of client #{} changed by {}", &[&id.to_string(), &crate::i18n::money(&crate::i18n::default(), form.cents)])).await?;
    ok(json!({ "client_id": id, "credit_cents": billing::credit_balance(&app.db, id).await? }))
}

async fn invoice_status(app: &App, id: i64) -> Api {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM invoices WHERE id = ?").bind(id).fetch_optional(&app.db).await?;
    ok(json!({ "id": id, "status": status.ok_or(Error::NotFound)? }))
}

/// One invoice with its lines, which the list leaves out.
async fn invoice(State(app): State<App>, _: Token, Path(id): Path<i64>) -> Api {
    let s = crate::settings::load(&app.db).await?;
    let invoice = super::client::invoice_any(&app, &s, id).await?.ok_or(Error::NotFound)?;
    let items: Vec<(String, String, i64, Option<i64>, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT description, details, amount_cents, service_id, period, period_end FROM invoice_items WHERE invoice_id = ? ORDER BY id")
            .bind(id)
            .fetch_all(&app.db)
            .await?;
    let mut out = serde_json::to_value(invoice).map_err(anyhow::Error::from)?;
    out["items"] = items
        .into_iter()
        .map(|(description, details, amount_cents, service_id, period_start, period_end)| {
            json!({ "description": description, "details": details, "amount_cents": amount_cents, "service_id": service_id, "period_start": period_start, "period_end": period_end })
        })
        .collect();
    ok(out)
}

async fn invoice_paid(State(app): State<App>, Token(user): Token, Path(id): Path<i64>) -> Api {
    billing::mark_paid(&app, id, "api", Some(user.id)).await?;
    // Twice is harmless; "paid" for an invoice that was cancelled meanwhile booked nothing, and
    // the caller has money nobody knows of.
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM invoices WHERE id = ? AND cancels IS NULL").bind(id).fetch_optional(&app.db).await?;
    if status.ok_or(Error::NotFound)? != "paid" {
        return Err(ApiError(StatusCode::BAD_REQUEST, crate::i18n::tr("This invoice is cancelled; the payment was not booked.")));
    }
    invoice_status(&app, id).await
}

#[derive(Deserialize)]
struct NewInvoice {
    client_id: i64,
    description: String,
    amount_cents: i64,
}

async fn invoice_new(State(app): State<App>, Token(user): Token, Json(form): Json<NewInvoice>) -> Api {
    if !(1..=100_000_000_000).contains(&form.amount_cents) {
        // The form's own message talks about typing "9.99", which means nothing here.
        return Err(super::bad("amount_cents must be between 1 and 100000000000").into());
    }
    let invoice_id = super::admin::invoice_for(&app, &user, form.client_id, &form.description, form.amount_cents).await?;
    ok(json!({ "invoice_id": invoice_id }))
}

/// The invoice's status after a cancel or refund; 400 if it is not cancelled now (billing leaves
/// an invoice in the wrong state alone, and a script must not take that for done).
async fn changed(app: &App, id: i64, refusal: &str) -> Api {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM invoices WHERE id = ?").bind(id).fetch_optional(&app.db).await.map_err(anyhow::Error::from)?;
    if status.is_some_and(|status| status != "cancelled") {
        return Err(ApiError(StatusCode::BAD_REQUEST, refusal.into()));
    }
    invoice_status(app, id).await
}

async fn invoice_cancel(State(app): State<App>, Token(user): Token, Path(id): Path<i64>) -> Api {
    billing::cancel_invoice(&app, id, Some(user.id)).await?;
    changed(&app, id, "only an unpaid invoice can be cancelled").await
}

async fn invoice_refund(State(app): State<App>, Token(user): Token, Path(id): Path<i64>) -> Api {
    // Only what was paid: an invoice cancelled while unpaid, or a cancellation document, got no money to send back.
    let paid: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM invoices WHERE id = ? AND paid_at IS NOT NULL AND cancels IS NULL)").bind(id).fetch_one(&app.db).await.map_err(anyhow::Error::from)?;
    if !paid {
        return Err(ApiError(StatusCode::BAD_REQUEST, "only a paid invoice can be refunded".into()));
    }
    // A refusal (not paid, the gateway says no) is the caller's to read, not a fault of ours.
    billing::refund_invoice(&app, id, Some(user.id)).await.map_err(|e| super::bad(format!("{e:#}")))?;
    changed(&app, id, "only a paid invoice can be refunded").await
}

#[derive(Deserialize)]
struct RefundPart {
    cents: i64,
    reason: String,
}

async fn invoice_refund_part(State(app): State<App>, Token(user): Token, Path(id): Path<i64>, Json(form): Json<RefundPart>) -> Api {
    let (document, sent) =
        billing::refund_part(&app, id, form.cents, &form.reason, Some(user.id)).await.map_err(|e| super::bad(format!("{e:#}")))?;
    ok(json!({ "id": id, "document_id": document, "money_sent": sent }))
}

async fn service_action(State(app): State<App>, Token(user): Token, Path((id, action)): Path<(i64, String)>) -> Api {
    let action = Action::parse(&action).ok_or(Error::NotFound)?;
    billing::service_action(&app, id, action, Some(user.id)).await.map_err(|e| super::bad(format!("{e:#}")))?;
    ok(json!({ "id": id, "status": action.status() }))
}
