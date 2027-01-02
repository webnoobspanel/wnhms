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
        .route("/api/v1/clients", get(clients))
        .route("/api/v1/products", get(products))
        .route("/api/v1/services", get(services))
        .route("/api/v1/invoices", get(invoice_list))
        .route("/api/v1/tickets", get(tickets))
        .route("/api/v1/orders", post(order))
        .route("/api/v1/invoices/{id}/paid", post(invoice_paid))
        .route("/api/v1/invoices/{id}/cancel", post(invoice_cancel))
        .route("/api/v1/invoices/{id}/refund", post(invoice_refund))
        .route("/api/v1/services/{id}/{action}", post(service_action))
}

/// Errors as `{"error": "..."}` with the matching status.
pub struct ApiError(StatusCode, String);

impl<E: Into<Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        match e.into() {
            Error::Bad(msg) => Self(StatusCode::BAD_REQUEST, msg),
            Error::NotFound => Self(StatusCode::NOT_FOUND, "not found".into()),
            Error::Forbidden | Error::Redirect(_) => Self(StatusCode::FORBIDDEN, "access denied".into()),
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

async fn invoice_list(State(app): State<App>, _: Token, Query(q): Query<ListQuery>) -> Api {
    let s = settings::load(&app.db).await?;
    ok(invoices(&app.db, &s, q.client, &q).await?)
}

async fn tickets(State(app): State<App>, _: Token, Query(q): Query<ListQuery>) -> Api {
    ok(list::<Ticket>(&app.db, TICKETS, q.client, &q).await?)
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

async fn invoice_status(app: &App, id: i64) -> Api {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM invoices WHERE id = ?").bind(id).fetch_optional(&app.db).await?;
    ok(json!({ "id": id, "status": status.ok_or(Error::NotFound)? }))
}

async fn invoice_paid(State(app): State<App>, Token(user): Token, Path(id): Path<i64>) -> Api {
    billing::mark_paid(&app, id, "api", Some(user.id)).await?;
    invoice_status(&app, id).await
}

async fn invoice_cancel(State(app): State<App>, Token(user): Token, Path(id): Path<i64>) -> Api {
    billing::cancel_invoice(&app, id, Some(user.id)).await?;
    invoice_status(&app, id).await
}

async fn invoice_refund(State(app): State<App>, Token(user): Token, Path(id): Path<i64>) -> Api {
    billing::refund_invoice(&app, id, Some(user.id)).await?;
    invoice_status(&app, id).await
}

async fn service_action(State(app): State<App>, Token(user): Token, Path((id, action)): Path<(i64, String)>) -> Api {
    let action = Action::parse(&action).ok_or(Error::NotFound)?;
    billing::service_action(&app, id, action, Some(user.id)).await.map_err(|e| super::bad(format!("{e:#}")))?;
    ok(json!({ "id": id, "status": action.status() }))
}
