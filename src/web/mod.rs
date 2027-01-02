//! HTTP layer. Pages are server-rendered from `templates/` (editable without recompiling).

mod admin;
mod api;
pub mod client;
mod public;
#[cfg(test)]
mod tests;

use crate::auth::User;
use crate::settings::{self, Settings};
use crate::i18n::{self, tr};
use crate::App;
use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::Router;
use minijinja::{context, value::Serde, Value};
use serde::{Deserialize, Serialize};
use sqlx::sqlite::SqliteRow;
use sqlx::{FromRow, SqlitePool};

pub enum Error {
    /// Nobody is logged in; holds the page that was asked for.
    Login(String),
    Forbidden,
    NotFound,
    /// The user's fault; the message is shown to them.
    Bad(String),
    Internal(anyhow::Error),
}

/// Whether the login may lead to this address afterwards: a plain path of this site with, at
/// most, a plain query (a filtered list); nothing that could name another site or end the cookie.
pub fn next_ok(address: &str) -> bool {
    let (path, query) = address.split_once('?').unwrap_or((address, ""));
    path.starts_with('/')
        && path != "/dashboard"
        && !path.contains("//")
        && path.bytes().all(|b| b.is_ascii_alphanumeric() || b"/_-.".contains(&b))
        && query.bytes().all(|b| b.is_ascii_alphanumeric() || b"=&_-.%+".contains(&b))
}

/// Whether a client may use this as their address: the bare address and nothing around it.
/// Mail is sent to what the mail library reads out of the text, and it reads `x<kim@host>` as
/// kim's; every spelling would count as another address for the limits and the unique index.
/// `@invalid` is where closed accounts are parked.
pub fn email_ok(email: &str) -> bool {
    email.len() <= 254 && email.parse::<lettre::Address>().is_ok() && !email.to_ascii_lowercase().ends_with("@invalid")
}

#[cfg(test)]
#[test]
fn only_bare_addresses() {
    // What the check is for: the mail would go to kim.
    let read: lettre::message::Mailbox = "a1<kim@x.de>".parse().unwrap();
    assert_eq!(read.email.to_string(), "kim@x.de");
    for ok in ["kim@x.de", "Kim.Kunde+shop@sub.example.com", "kim@müller.de"] {
        assert!(email_ok(ok), "{ok}");
    }
    for wrong in ["a1<kim@x.de>", "Kim <kim@x.de>", "kim @x.de", "kim@x.de, lea@x.de", "kim", "closed-7@invalid", "x@INVALID", ""] {
        assert!(!email_ok(wrong), "{wrong}");
    }
}

pub fn bad(msg: impl Into<String>) -> Error {
    Error::Bad(msg.into())
}

/// What is printed on every invoice besides the name: one line each (the address a few), and no
/// novel. The same for the profile form, the API and the import.
pub fn details_ok(company: &str, address: &str, vat_id: &str) -> bool {
    let one_line = |text: &str, max: usize| text.chars().count() <= max && !text.chars().any(char::is_control);
    one_line(company, 200) && one_line(vat_id, 30) && address.chars().count() <= 500 && address.lines().count() <= 8 && !address.chars().any(|c| c.is_control() && c != '\n' && c != '\r')
}

/// A person's name as typed and trimmed: something, on one line, of a length that fits a letterhead.
/// Names go into mails, invoices and lists; line breaks and other control characters have no place there.
pub fn name_ok(name: &str) -> bool {
    !name.is_empty() && name.chars().count() <= 100 && !name.chars().any(char::is_control)
}

#[cfg(test)]
#[test]
fn names_are_one_short_line() {
    assert!(name_ok("Kim Muster") && name_ok("Zoë Çelik-Müller") && name_ok(&"x".repeat(100)));
    assert!(!name_ok("") && !name_ok("Kim\n# Rechnung") && !name_ok("Kim\tMuster") && !name_ok(&"x".repeat(101)));
}

impl<E: Into<anyhow::Error>> From<E> for Error {
    fn from(e: E) -> Self {
        Self::Internal(e.into())
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        match self {
            Self::Login(wanted) if next_ok(&wanted) => {
                // Kept for ten minutes, in a cookie: the address of the login page stays the same.
                let keep = format!("next={wanted}; Path=/; HttpOnly; SameSite=Lax; Max-Age=600");
                ([(axum::http::header::SET_COOKIE, keep)], Redirect::to("/login")).into_response()
            }
            Self::Login(_) => Redirect::to("/login").into_response(),
            Self::Forbidden => (StatusCode::FORBIDDEN, tr("Access denied")).into_response(),
            Self::NotFound => (StatusCode::NOT_FOUND, tr("Not found")).into_response(),
            Self::Bad(msg) => (StatusCode::BAD_REQUEST, msg).into_response(),
            Self::Internal(e) => {
                eprintln!("error: {e:#}");
                (StatusCode::INTERNAL_SERVER_ERROR, tr("Internal error")).into_response()
            }
        }
    }
}

pub type Page = Result<Response, Error>;

pub fn router(app: App) -> Router {
    Router::new()
        .merge(public::routes())
        .merge(client::routes())
        .merge(admin::routes())
        .merge(api::routes_json())
        .merge(crate::sepa::routes())
        .route("/static/{file}", axum::routing::get(static_file))
        .route("/lang/{code}", axum::routing::post(set_language))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app)
}

/// CSRF defence plus security headers. Browsers send Origin on every form POST; we reject
/// foreign ones (anything but BASE_URL or the host the request itself names). Requests without Origin (gateway webhooks, curl) carry no browser cookies we'd trust
/// cross-site anyway, because the session cookie is SameSite=Lax.
async fn guard(State(app): State<App>, req: Request, next: Next) -> Response {
    let lang = {
        let header_str = |name: header::HeaderName| req.headers().get(name).and_then(|v| v.to_str().ok());
        let cookie = header_str(header::COOKIE).and_then(|c| c.split(';').find_map(|c| c.trim().strip_prefix("lang=")));
        i18n::pick(cookie, header_str(header::ACCEPT_LANGUAGE))
    };
    if req.method() != Method::GET && req.method() != Method::HEAD {
        if let Some(origin) = req.headers().get(header::ORIGIN) {
            // Our own pages post to the host they came from: BASE_URL, or the same server under
            // another of its names (localhost and 127.0.0.1). A foreign site's origin is neither,
            // and our session cookie is not sent to a host name that only points here.
            let own_host = req.headers().get(header::HOST).is_some_and(|host| {
                let origin = origin.as_bytes();
                [&b"http://"[..], b"https://"].iter().any(|scheme| origin.strip_prefix(*scheme) == Some(host.as_bytes()))
            });
            if origin.as_bytes() != app.base_url.as_bytes() && !own_host {
                let msg = i18n::tf(&lang, "The request's origin does not match BASE_URL ({}).", &[&app.base_url]);
                return (StatusCode::FORBIDDEN, msg).into_response();
            }
        }
    }
    // A browser gets refusals as a page in the site's look; programs (the API, webhooks) get the bare text.
    let browser = !req.uri().path().starts_with("/api/")
        && req.headers().get(header::ACCEPT).and_then(|v| v.to_str().ok()).is_some_and(|accept| accept.contains("text/html"));
    let headers = req.headers().clone();
    // Everything below (handlers, templates, error texts) reads the language from this scope.
    let mut res = i18n::scope(lang, async {
        let res = next.run(req).await;
        if browser { error_page(&app, &headers, res).await } else { res }
    })
    .await;
    for (name, value) in [
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
        // Reset links carry a token in the URL; never leak URLs to other sites.
        (header::REFERRER_POLICY, "same-origin"),
        (header::CONTENT_SECURITY_POLICY, "default-src 'self'; frame-ancestors 'none'"),
        // An installation that is reached by HTTPS tells browsers to never try plain HTTP, where
        // the session cookie (marked Secure) would not be sent anyway and a login could be read.
        (header::STRICT_TRANSPORT_SECURITY, if app.base_url.starts_with("https://") { "max-age=31536000" } else { "" }),
    ] {
        if !value.is_empty() {
            res.headers_mut().insert(name, HeaderValue::from_static(value));
        }
    }
    // Pages show invoices, addresses and passwords: no browser or proxy keeps a copy, so the
    // back button after a logout shows nothing. Static files say themselves how long they keep.
    if !res.headers().contains_key(header::CACHE_CONTROL) {
        res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    res
}

/// Turns a refusal that is one line of text into the `error.html` page; anything else passes.
async fn error_page(app: &App, headers: &header::HeaderMap, res: Response) -> Response {
    // An address nobody answers comes back without any content.
    let plain = res.headers().get(header::CONTENT_TYPE).is_none_or(|kind| kind.as_bytes().starts_with(b"text/plain"));
    if !plain || !(res.status().is_client_error() || res.status().is_server_error()) {
        return res;
    }
    let status = res.status();
    let message = match axum::body::to_bytes(res.into_body(), 64 * 1024).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => String::new(),
    };
    let message = match status {
        _ if !message.is_empty() => message,
        StatusCode::NOT_FOUND => tr("Not found"),
        _ => status.canonical_reason().unwrap_or_default().to_owned(),
    };
    let user = crate::auth::current_user(app, headers).await.ok().flatten();
    match render(app, "error.html", user.as_ref(), context! { message => &message, status => status.as_u16() }).await {
        Ok(mut page) => {
            *page.status_mut() = status;
            page
        }
        // The page itself failed (the database is gone, a theme's template is broken): the bare text.
        Err(_) => (status, message).into_response(),
    }
}

/// Remembers the visitor's language choice in a cookie (and on their account, for mails),
/// then sends them back to where they were.
async fn set_language(State(app): State<App>, axum::extract::Path(code): axum::extract::Path<String>, headers: axum::http::HeaderMap) -> Page {
    let lang = i18n::pick(Some(&code), None);
    if let Some(user) = crate::auth::current_user(&app, &headers).await? {
        sqlx::query("UPDATE users SET lang = ? WHERE id = ?").bind(&lang).bind(user.id).execute(&app.db).await?;
    }
    // Only follow a Referer that points back at us.
    let back = headers
        .get(header::REFERER)
        .and_then(|v| v.to_str().ok())
        .and_then(|r| r.strip_prefix(&*app.base_url))
        // "//host" would be another site again.
        .filter(|path| path.starts_with('/') && !path.starts_with("//"))
        .unwrap_or("/");
    // The answer to a form (a refusal, say) has that form's address, which only takes the form:
    // back to the page the form is on.
    let back = match *back.split('/').collect::<Vec<_>>() {
        ["", "profile", _, ..] => "/profile".to_owned(),
        ["", kind @ ("services" | "invoices" | "tickets"), id, _, ..] | ["", "admin", kind @ ("services" | "invoices" | "tickets"), id, _, ..] => format!("/{kind}/{id}"),
        ["", "admin", kind @ ("clients" | "products"), id, _, ..] => format!("/admin/{kind}/{id}"),
        ["", "credit", ..] | ["", "tickets"] => "/dashboard".to_owned(),
        _ => back.to_owned(),
    };
    let cookie = format!("lang={lang}; Path=/; SameSite=Lax; Max-Age=31536000");
    Ok(([(header::SET_COOKIE, cookie)], Redirect::to(&back)).into_response())
}

/// Serves CSS, fonts and images: from the chosen theme's `static/` if it has the file, else from
/// STATIC_DIR (default `static/`). Flat directories, plain file names only.
async fn static_file(axum::extract::State(app): axum::extract::State<App>, axum::extract::Path(file): axum::extract::Path<String>) -> Response {
    let kind = match file.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && file.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)) && !file.contains("..") => match ext {
            "css" => "text/css; charset=utf-8",
            "ttf" => "font/ttf",
            "woff2" => "font/woff2",
            "svg" => "image/svg+xml",
            "png" => "image/png",
            "jpg" => "image/jpeg",
            "webp" => "image/webp",
            "ico" => "image/x-icon",
            _ => return StatusCode::NOT_FOUND.into_response(),
        },
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let theme = crate::settings::load(&app.db).await.ok().and_then(|s| crate::theme_dir(s["theme"].trim()));
    let themed = match theme {
        Some(dir) => tokio::fs::read(dir.join("static").join(&file)).await.ok(),
        None => None,
    };
    let dir = std::env::var("STATIC_DIR").unwrap_or_else(|_| "static".into());
    let found = match themed {
        Some(bytes) => Ok(bytes),
        None => tokio::fs::read(std::path::Path::new(&dir).join(&file)).await,
    };
    match found {
        Ok(bytes) => ([(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, "public, max-age=3600")], bytes).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Renders a template. Every page gets `user` (may be none), `site` (the company name),
/// `legal_links`, `lang` and `languages`.
pub async fn render(app: &App, name: &str, user: Option<&User>, ctx: Value) -> Page {
    let s = crate::settings::load(&app.db).await?;
    let ctx = context! {
        user => Serde(user),
        site => if s["company_name"].is_empty() { "webnoobs" } else { &s["company_name"] },
        legal_links => Serde(crate::settings::legal_links(&s["legal_links"])),
        // The menu links to the news only once there are some.
        has_news => sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM news)").fetch_one(&app.db).await?,
        has_help => sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM help)").fetch_one(&app.db).await?,
        // The menu shows the cart while something waits in it.
        cart_count => match user {
            Some(user) => sqlx::query_scalar::<_, i64>("SELECT count(*) FROM cart WHERE user_id = ?").bind(user.id).fetch_one(&app.db).await?,
            None => 0,
        },
        theme => s["theme"].trim(),
        lang => i18n::current(),
        html_lang => i18n::base(&i18n::current()),
        languages => Serde(i18n::languages()),
        ..ctx
    };
    let site = if s["company_name"].is_empty() { "webnoobs" } else { &s["company_name"] };
    Ok(Html(titled(app.template(&s, name)?.render(ctx)?, site)).into_response())
}

/// A page that sets no title of its own gets its heading in front of the site's name, so tabs,
/// bookmarks and screen readers can tell the pages apart. Done here and not in each template,
/// so a theme's own pages get it too.
fn titled(html: String, site: &str) -> String {
    let site = minijinja::HtmlEscape(site).to_string();
    let inner = |tag: &str| {
        let start = html.find(&format!("<{tag}"))?;
        let from = start + html[start..].find('>')? + 1;
        Some((from, from + html[from..].find(&format!("</{tag}>"))?))
    };
    let (Some((from, to)), Some((h_from, h_to))) = (inner("title"), inner("h1")) else { return html };
    if html[from..to].trim() != site {
        return html;
    }
    // The heading's text without its tags ("Kim <span class="muted">#2</span>" is "Kim #2").
    let mut in_tag = false;
    let text: String = html[h_from..h_to].chars().filter(|&c| { in_tag = c == '<' || (in_tag && c != '>'); !in_tag && c != '>' }).collect();
    let heading = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if heading.is_empty() || heading == site {
        return html;
    }
    format!("{}{heading} \u{2013} {site}{}", &html[..from], &html[to..])
}

#[cfg(test)]
#[test]
fn pages_are_titled_by_their_heading() {
    let page = |title: &str, h1: &str| format!("<head><title>{title}</title></head><body><h1>{h1}</h1></body>");
    assert!(titled(page("A &amp; B", "Kim\n <span class=\"muted\">#2</span>"), "A & B").contains("<title>Kim #2 \u{2013} A &amp; B</title>"));
    assert!(titled(page("Invoice 7", "Invoice"), "Shop").contains("<title>Invoice 7</title>"), "an own title stays");
    assert!(titled(page("Shop", "Shop"), "Shop").contains("<title>Shop</title>"));
    assert_eq!(titled("no head at all".into(), "Shop"), "no head at all");
}

pub fn redirect(to: &str) -> Page {
    Ok(Redirect::to(to).into_response())
}

// ---- rows and lists ---------------------------------------------------------------------

#[derive(Serialize, FromRow)]
pub struct Product {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub price_cents: i64,
    pub cycle: String,
    pub module: String,
    pub config: String,
    pub active: bool,
    pub ask: String,
    pub setup_cents: i64,
    /// Heading in the shop; '' = none.
    pub category: String,
    /// How many more can be ordered; -1 = no limit.
    pub stock: i64,
    /// Not listed in the shop; whoever has the link to its order page can still order it.
    pub hidden: bool,
}

#[derive(Serialize, FromRow)]
pub struct Service {
    pub id: i64,
    pub user_id: i64,
    pub product: String,
    pub email: String,
    pub status: String,
    pub next_due: Option<String>,
    pub price_cents: i64,
    pub cycle: String,
    pub cancel_at_period_end: bool,
    pub data: String,
    pub label: String,
}

#[derive(Serialize, FromRow)]
pub struct Invoice {
    pub id: i64,
    /// Display number, e.g. RE-00012. Filled in by `number`, not stored.
    #[sqlx(skip)]
    pub number: String,
    pub user_id: i64,
    pub email: String,
    pub status: String,
    pub total_cents: i64,
    pub tax_cents: i64,
    pub tax_rate_bp: i64,
    pub small_business: bool,
    pub reverse_charge: bool,
    pub sepa_file_id: Option<i64>,
    pub due_date: String,
    pub created_at: String,
    pub paid_at: Option<String>,
    pub gateway: Option<String>,
    /// Set on a cancellation or correction document: the invoice it is about.
    pub cancels: Option<i64>,
    /// A correction document: it gives back part of the invoice, which stays paid.
    pub partial: bool,
    /// A request to pay in credit, not an invoice for a service.
    pub topup: bool,
}

#[derive(Serialize, FromRow)]
pub struct Ticket {
    pub id: i64,
    pub user_id: i64,
    pub email: String,
    pub subject: String,
    pub status: String,
}

pub const PAGE_SIZE: i64 = 50;

/// `?page=2&status=unpaid` on list pages.
#[derive(Deserialize, Default)]
pub struct ListQuery {
    page: Option<i64>,
    status: Option<String>,
    /// API only: limit the list to one client.
    client: Option<i64>,
    /// Search text.
    q: Option<String>,
}

impl ListQuery {
    /// The page asked for, at least the first; capped so that no offset overflows.
    fn page(&self) -> i64 {
        self.page.unwrap_or(1).clamp(1, 1_000_000)
    }
}

#[derive(Serialize)]
pub struct Listing<T> {
    pub rows: Vec<T>,
    pub page: i64,
    pub has_next: bool,
    pub status: String,
    pub q: String,
}

// Each list query takes ?1 owner (NULL = everyone), ?2 status (NULL = any), ?3 limit, ?4 offset,
// ?5 search text (NULL = everything): part of the client's name or email or of the row's own
// text, or its number ("RE-00012" and "12" both find invoice 12). Invoices know one status more
// than they store: "past due", unpaid ones past their due date.
// shortcut: SQLite's lower() knows A to Z only, so the German capital umlauts are folded by hand
// ("özdemir" finds "Özdemir"); other capitals beyond ASCII (É, Ç, Ş) match as typed only.
// Register a Unicode lower() or store a folded column once clients come from elsewhere.

pub const SERVICES: &str = "SELECT s.id, s.user_id, p.name AS product, u.email, s.status, s.next_due,
        s.price_cents, p.cycle, s.cancel_at_period_end, s.data, s.label
    FROM services s JOIN products p ON p.id = s.product_id JOIN users u ON u.id = s.user_id
    WHERE (?1 IS NULL OR s.user_id = ?1) AND (?2 IS NULL OR s.status = ?2)
      AND (?5 IS NULL OR instr(replace(replace(replace(lower(u.email || ' ' || u.name || ' ' || p.name || ' ' || s.label), 'Ä', 'ä'), 'Ö', 'ö'), 'Ü', 'ü'), replace(replace(replace(lower(?5), 'Ä', 'ä'), 'Ö', 'ö'), 'Ü', 'ü')) OR s.id = CAST(ltrim(?5, 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz-#. ') AS INTEGER))
    ORDER BY s.id DESC LIMIT ?3 OFFSET ?4";

pub const INVOICES: &str = "SELECT v.id, v.user_id, u.email, v.status, v.total_cents, v.tax_cents, v.tax_rate_bp,
        v.small_business, v.reverse_charge, v.sepa_file_id, v.due_date, v.created_at, v.paid_at, v.gateway, v.cancels, v.partial, v.topup
    FROM invoices v JOIN users u ON u.id = v.user_id
    WHERE (?1 IS NULL OR v.user_id = ?1)
      AND (?2 IS NULL OR v.status = ?2 OR (?2 = 'past due' AND v.status = 'unpaid' AND v.due_date < date('now', 'localtime')))
      AND (?5 IS NULL OR instr(replace(replace(replace(lower(u.email || ' ' || u.name || ' ' || u.company), 'Ä', 'ä'), 'Ö', 'ö'), 'Ü', 'ü'), replace(replace(replace(lower(?5), 'Ä', 'ä'), 'Ö', 'ö'), 'Ü', 'ü')) OR v.id = CAST(ltrim(?5, 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz-#. ') AS INTEGER))
    ORDER BY v.id DESC LIMIT ?3 OFFSET ?4";

pub const TICKETS: &str = "SELECT t.id, t.user_id, u.email, t.subject, t.status
    FROM tickets t JOIN users u ON u.id = t.user_id
    WHERE (?1 IS NULL OR t.user_id = ?1) AND (?2 IS NULL OR t.status = ?2)
      AND (?5 IS NULL OR instr(replace(replace(replace(lower(u.email || ' ' || u.name || ' ' || t.subject), 'Ä', 'ä'), 'Ö', 'ö'), 'Ü', 'ü'), replace(replace(replace(lower(?5), 'Ä', 'ä'), 'Ö', 'ö'), 'Ü', 'ü')) OR t.id = CAST(ltrim(?5, 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz-#. ') AS INTEGER))
    ORDER BY t.status = 'closed', t.status = 'answered', t.id DESC LIMIT ?3 OFFSET ?4";

pub async fn list<T>(db: &SqlitePool, sql: &'static str, owner: Option<i64>, q: &ListQuery) -> sqlx::Result<Listing<T>>
where
    T: for<'r> FromRow<'r, SqliteRow> + Send + Unpin,
{
    let page = q.page();
    let status = q.status.as_deref().filter(|s| !s.is_empty());
    let search = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    // One row more than a page tells us whether a next page exists.
    let mut rows: Vec<T> = sqlx::query_as(sql)
        .bind(owner)
        .bind(status)
        .bind(PAGE_SIZE + 1)
        .bind((page - 1) * PAGE_SIZE)
        .bind(search)
        .fetch_all(db)
        .await?;
    let has_next = rows.len() as i64 > PAGE_SIZE;
    rows.truncate(PAGE_SIZE as usize);
    Ok(Listing { rows, page, has_next, status: status.unwrap_or_default().into(), q: search.unwrap_or_default().into() })
}

pub async fn invoices(db: &SqlitePool, s: &Settings, owner: Option<i64>, q: &ListQuery) -> sqlx::Result<Listing<Invoice>> {
    let mut listing: Listing<Invoice> = list(db, INVOICES, owner, q).await?;
    for invoice in &mut listing.rows {
        invoice.number = settings::invoice_number(s, invoice.id);
    }
    Ok(listing)
}

#[cfg(test)]
#[tokio::test]
async fn https_installations_tell_browsers_to_stay_on_https() {
    use tower::ServiceExt;
    for (base_url, expected) in [("http://test", None), ("https://billing.example.com", Some("max-age=31536000"))] {
        let app = App { base_url: base_url.into(), ..crate::test_app().await };
        let res = router(app).oneshot(axum::http::Request::get("/health").body(axum::body::Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.headers().get(header::STRICT_TRANSPORT_SECURITY).map(|v| v.to_str().unwrap()), expected, "{base_url}");
    }
}

#[cfg(test)]
#[tokio::test]
async fn pages_are_not_kept_but_static_files_are() {
    use tower::ServiceExt;
    for (path, expected) in [("/login", "no-store"), ("/dashboard", "no-store"), ("/static/app.css", "public, max-age=3600")] {
        let res = router(crate::test_app().await).oneshot(axum::http::Request::get(path).body(axum::body::Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.headers()[header::CACHE_CONTROL], expected, "{path}");
    }
}
