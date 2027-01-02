//! Walks the real router and templates like a browser would. Catches broken templates,
//! missing access checks and wrong redirects.

use crate::App;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use tower::ServiceExt;

/// One browser: remembers its cookies and prefers one language.
struct Browser {
    router: Router,
    cookie: String,
    accept_language: &'static str,
    /// API token, sent as `Authorization: Bearer`.
    bearer: String,
}

/// German law wants the recipient's address on an invoice above 250 EUR: the order form asks a
/// client without one, keeps it in the profile, and a large order is refused without it.
#[tokio::test]
async fn an_order_asks_for_the_postal_address() {
    let app = crate::test_app().await;
    sqlx::query("INSERT INTO products (name, price_cents, cycle, module) VALUES ('Small', 1190, 'monthly', 'manual'), ('Big', 30000, 'monthly', 'manual')").execute(&app.db).await.unwrap();
    let mut client = Browser::new(&app);
    client.post("/register", "name=Kim&email=kim%40x.de&password=supersecret1").await;
    let address = || async { sqlx::query_scalar::<_, String>("SELECT address FROM users WHERE email = 'kim@x.de'").fetch_one(&app.db).await.unwrap() };
    // Asked for on both forms, required only for the large order; a small one goes through without.
    assert!(client.page("/order/1").await.contains("name=\"address\" rows=\"3\" maxlength=\"500\" autocomplete=\"street-address\">"));
    assert!(client.page("/order/2").await.contains("autocomplete=\"street-address\" required>"));
    assert!(!client.page("/dashboard").await.contains("keine Postanschrift"), "nothing billed yet, nothing to point out");
    assert_eq!(client.post("/order/1", "").await, "/invoices/1");
    assert!(client.page("/dashboard").await.contains("keine Postanschrift. <a href=\"/profile\">"), "the client area points at the missing address");
    let refused = client.send("POST", "/order/2", "", Some("http://test")).await;
    assert!(refused.status == StatusCode::BAD_REQUEST && refused.body.contains("250 Euro"), "{}", refused.body);
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM invoices").fetch_one(&app.db).await.unwrap(), 1, "nothing is left of the refused order");
    assert_eq!(client.send("POST", "/order/2", &format!("address={}", "x".repeat(501)), Some("http://test")).await.status, StatusCode::BAD_REQUEST);
    // With the address the order goes through, the address is in the profile and on the invoice.
    assert_eq!(client.post("/order/2", "address=Weg+1%0A50667+K%C3%B6ln").await, "/invoices/2");
    assert_eq!(address().await, "Weg 1\n50667 K\u{f6}ln");
    assert!(client.page("/invoices/2").await.contains("50667 K\u{f6}ln"));
    assert!(!client.page("/dashboard").await.contains("keine Postanschrift"));
    // It is not asked again, and a form that sends one anyway does not overwrite the profile.
    assert!(!client.page("/order/1").await.contains("name=\"address\""));
    client.post("/order/1", "address=Anderswo+9").await;
    assert_eq!(address().await, "Weg 1\n50667 K\u{f6}ln");
    // The cart asks the same way.
    sqlx::query("UPDATE users SET address = ''").execute(&app.db).await.unwrap();
    client.post("/order/2", "cart=1").await;
    assert!(client.page("/cart").await.contains("autocomplete=\"street-address\" required>"));
    assert_eq!(client.send("POST", "/cart", "", Some("http://test")).await.status, StatusCode::BAD_REQUEST);
    client.post("/cart", "address=Weg+2").await;
    assert_eq!(address().await, "Weg 2");
}

struct Reply {
    status: StatusCode,
    location: String,
    body: String,
}

#[tokio::test]
async fn the_confirmation_link_can_be_sent_again() {
    let app = crate::test_app().await;
    let mut new = Browser::new(&app);
    new.post("/register", "name=Neu&email=neu%40x.de&password=supersecret1").await;
    let links = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM emails WHERE to_addr = 'neu@x.de' AND body LIKE '%/verify/%'").fetch_one(&app.db).await.unwrap()
    };
    assert!(new.page("/profile").await.contains("action=\"/profile/confirm\""));
    // Right after the welcome mail there is nothing to send again.
    let soon = new.send("POST", "/profile/confirm", "", Some("http://test")).await;
    assert!(soon.status == StatusCode::OK && soon.body.contains("f\u{fc}nf Minuten"), "{}", soon.body);
    assert_eq!(links().await, 1);
    sqlx::query("UPDATE emails SET created_at = datetime('now', '-6 minutes')").execute(&app.db).await.unwrap();
    assert!(new.send("POST", "/profile/confirm", "", Some("http://test")).await.body.contains("wieder unterwegs"));
    assert_eq!(links().await, 2);
    // Not while the address is being changed, and not once it is confirmed.
    sqlx::query("UPDATE emails SET created_at = datetime('now', '-6 minutes')").execute(&app.db).await.unwrap();
    sqlx::query("UPDATE users SET pending_email = 'other@x.de' WHERE email = 'neu@x.de'").execute(&app.db).await.unwrap();
    assert_eq!(new.post("/profile/confirm", "").await, "/profile");
    sqlx::query("UPDATE users SET pending_email = '', email_verified = 1 WHERE email = 'neu@x.de'").execute(&app.db).await.unwrap();
    assert_eq!(new.post("/profile/confirm", "").await, "/profile");
    assert_eq!(links().await, 2);
    assert!(!new.page("/profile").await.contains("/profile/confirm"));
    // An admin is never held up for it and is not asked.
    sqlx::query("UPDATE users SET email_verified = 0 WHERE email = 'neu@x.de'").execute(&app.db).await.unwrap();
    assert!(new.page("/profile").await.contains("/profile/confirm"));
    sqlx::query("UPDATE users SET is_admin = 1 WHERE email = 'neu@x.de'").execute(&app.db).await.unwrap();
    assert!(!new.page("/profile").await.contains("/profile/confirm"));
}

impl Browser {
    fn new(app: &App) -> Self {
        Self { router: super::router(app.clone()), cookie: String::new(), accept_language: "de-DE,de;q=0.9,en;q=0.5", bearer: String::new() }
    }

    async fn send(&mut self, method: &str, path: &str, form: &str, origin: Option<&str>) -> Reply {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::COOKIE, &self.cookie)
            .header(header::ACCEPT_LANGUAGE, self.accept_language)
            // A body that starts like a multipart upload with the boundary X is sent as one.
            .header(header::CONTENT_TYPE, if form.starts_with("--X\r\n") { "multipart/form-data; boundary=X" } else if form.starts_with('{') { "application/json" } else { "application/x-www-form-urlencoded" });
        if !self.bearer.is_empty() {
            req = req.header(header::AUTHORIZATION, format!("Bearer {}", self.bearer));
        }
        if let Some(origin) = origin {
            req = req.header(header::ORIGIN, origin);
        }
        let res = self.router.clone().oneshot(req.body(Body::from(form.to_owned())).unwrap()).await.unwrap();
        if let Some(set) = res.headers().get(header::SET_COOKIE) {
            // Replace the cookie of that name, keep the others.
            let new = set.to_str().unwrap().split(';').next().unwrap();
            let name = new.split('=').next().unwrap();
            let mut jar: Vec<&str> = self.cookie.split("; ").filter(|c| !c.is_empty() && c.split('=').next() != Some(name)).collect();
            jar.push(new);
            self.cookie = jar.join("; ");
        }
        let location = res.headers().get(header::LOCATION).map_or("", |v| v.to_str().unwrap()).to_owned();
        let status = res.status();
        let body = String::from_utf8(axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
        Reply { status, location, body }
    }

    /// GET that must succeed; returns the page.
    async fn page(&mut self, path: &str) -> String {
        let r = self.send("GET", path, "", None).await;
        assert_eq!(r.status, StatusCode::OK, "GET {path}: {}", r.body);
        r.body
    }

    /// POST that must redirect; returns where to.
    async fn post(&mut self, path: &str, form: &str) -> String {
        let r = self.send("POST", path, form, Some("http://test")).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "POST {path}: {}", r.body);
        r.location
    }

    async fn status(&mut self, method: &str, path: &str) -> StatusCode {
        self.send(method, path, "", None).await.status
    }
}

/// Every address under /admin, read from the source so that a new one is covered the day it is
/// written: a client and a visitor get nowhere, with GET and with POST. The same for the API
/// without a token: a login cookie is no key to it.
#[tokio::test]
async fn admin_addresses_refuse_clients_and_visitors() {
    let app = crate::test_app().await;
    let (mut client, mut visitor) = (Browser::new(&app), Browser::new(&app));
    client.post("/register", "name=Kim&email=kim%40x.de&password=supersecret1").await;
    let (mut routes, mut api) = (vec![], vec![]);
    for file in std::fs::read_dir("src/web").unwrap().flatten() {
        let source = std::fs::read_to_string(file.path()).unwrap();
        routes.extend(source.split(".route(\"/admin").skip(1).map(|rest| format!("/admin{}", rest.split('"').next().unwrap())));
        api.extend(source.split(".route(\"/api/").skip(1).map(|rest| format!("/api/{}", rest.split('"').next().unwrap())));
    }
    assert!(routes.len() > 20 && api.len() > 5, "the routes were not found: {routes:?} {api:?}");
    // Any value does for {id} and the like: the answer must not depend on it.
    let filled = |route: String| route.split('/').map(|part| if part.starts_with('{') { "1" } else { part }).collect::<Vec<_>>().join("/");
    for path in api.into_iter().map(filled) {
        for method in ["GET", "POST"] {
            for browser in [&mut client, &mut visitor] {
                let status = browser.send(method, &path, "", Some("http://test")).await.status;
                assert!(matches!(status, StatusCode::UNAUTHORIZED | StatusCode::METHOD_NOT_ALLOWED), "API without a token: {method} {path} -> {status}");
            }
        }
    }
    for path in routes.into_iter().map(filled) {
        for method in ["GET", "POST"] {
            let as_client = client.send(method, &path, "", Some("http://test")).await.status;
            assert!(matches!(as_client, StatusCode::FORBIDDEN | StatusCode::METHOD_NOT_ALLOWED), "client: {method} {path} -> {as_client}");
            let as_visitor = visitor.send(method, &path, "", Some("http://test")).await;
            let refused = as_visitor.location == "/login" || matches!(as_visitor.status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::METHOD_NOT_ALLOWED);
            assert!(refused, "visitor: {method} {path} -> {}", as_visitor.status);
        }
    }
}

#[tokio::test]
async fn full_journey() {
    let app = crate::test_app().await;
    let (mut admin, mut client, mut stranger) = (Browser::new(&app), Browser::new(&app), Browser::new(&app));

    // Nobody is logged in yet.
    assert_eq!(admin.send("GET", "/dashboard", "", None).await.location, "/login");
    assert!(admin.page("/").await.contains("<code>webnoobs admin you@example.com</code>"), "a fresh installation says how to become its admin");
    admin.page("/login").await;
    admin.page("/register").await;
    let short = admin.send("POST", "/register", "name=Boss&email=boss%40x.de&password=short", None).await;
    assert!(short.body.contains("mindestens 10 Zeichen"));

    assert_eq!(admin.post("/register", "name=Boss&email=boss%40x.de&password=supersecret1").await, "/dashboard");
    assert_eq!(admin.status("GET", "/admin").await, StatusCode::FORBIDDEN);
    sqlx::query("UPDATE users SET is_admin = 1").execute(&app.db).await.unwrap();

    // Settings: values are stored, secrets are not echoed back.
    admin.post("/admin/settings", "company_name=Acme+Hosting&bank_details=IBAN+DE00&smtp_url=smtps%3A%2F%2Fu%3Atopsecret%40h").await;
    let settings = admin.page("/admin/settings").await;
    assert!(settings.contains("Acme Hosting") && settings.contains("IBAN DE00"));
    assert!(!settings.contains("topsecret"));
    assert_eq!(admin.send("POST", "/admin/settings", "tax_rate=viel", None).await.status, StatusCode::BAD_REQUEST);
    for wrong in ["terminate_days=30+Tage", "topup_min=f%C3%BCnf", "admin_email=a%40x.de%2C+b%40x.de"] {
        assert_eq!(admin.send("POST", "/admin/settings", wrong, None).await.status, StatusCode::BAD_REQUEST, "{wrong}");
    }
    // A theme changes what it overrides (here the page frame and one style sheet), the rest stays.
    assert!(!admin.page("/admin").await.contains("theme.css") && admin.status("GET", "/static/theme.css").await == StatusCode::NOT_FOUND);
    assert!(admin.page("/admin/settings").await.contains("<option >forest</option>"));
    admin.post("/admin/settings", "theme=forest").await;
    assert!(admin.page("/admin/settings").await.contains("<option selected>forest</option>"));
    let themed = admin.page("/admin").await;
    assert!(themed.contains("/static/theme.css?t=forest") && themed.contains("/static/app.css?t=forest") && themed.contains("Acme Hosting"));
    assert!(admin.page("/static/theme.css").await.contains("--ink") && admin.page("/static/app.css").await.contains(".rail"));
    // The theme's own wording replaces ours, in the languages it names; the rest stays.
    assert!(themed.contains("Kundenportal") && !themed.contains("Kundenbereich") && themed.contains("Rechnungen"));
    admin.post("/admin/settings", "theme=").await;
    assert!(admin.page("/admin").await.contains("Kundenbereich"));
    for broken in ["tax_rate=1000", "mail_from=nobody", "smtp_url=nonsense", "theme=nope", "theme=..%2Fstatic"] {
        assert_eq!(admin.send("POST", "/admin/settings", broken, None).await.status, StatusCode::BAD_REQUEST, "{broken}");
    }
    assert_eq!(admin.send("POST", "/admin/settings", "mail_from=Acme+%3Cbilling%40example.com%3E&smtp_url=", None).await.status, StatusCode::SEE_OTHER);
    // A stored secret can be taken away again, with its own tick; then it is stored anew for the rest.
    assert!(admin.page("/admin/settings").await.contains("name=\"clear_smtp_url\" value=\"1\"> Gespeicherten Wert entfernen: SMTP"));
    admin.post("/admin/settings", "smtp_url=&clear_smtp_url=1").await;
    let (gone, page): (String, String) = (sqlx::query_scalar("SELECT value FROM settings WHERE key = 'smtp_url'").fetch_one(&app.db).await.unwrap(), admin.page("/admin/settings").await);
    assert!(gone.is_empty() && !page.contains("clear_smtp_url"));
    admin.post("/admin/settings", "smtp_url=smtps%3A%2F%2Fu%3Atopsecret%40h").await;
    admin.post("/admin/settings", "mail_from=").await; // off again: with mail delivery, new accounts confirm their address first

    // Products.
    let product = "name=Web+S&description=10+GB%0D%0A2+Domains&price=11%2C90&cycle=monthly&module=manual&config=";
    admin.post("/admin/products", product).await;
    let products = admin.page("/admin/products").await;
    assert!(products.contains("Web S"));
    // The module that does nothing says so; the form still sends its bare name.
    assert!(products.contains("manual (wird von Hand eingerichtet)</td>") && products.contains("<option value=\"manual\" selected>manual (wird von Hand eingerichtet)</option>"), "{products}");
    assert!(admin.page("/admin/products/1").await.contains("value=\"11.90\""));
    admin.post("/admin/products/1", &format!("{product}%7B%22plan%22%3A%22s%22%7D&active=1")).await;
    let bad_config = admin.send("POST", "/admin/products/1", &format!("{product}nope"), None).await;
    assert_eq!(bad_config.status, StatusCode::BAD_REQUEST);
    let bad_module = product.replace("module=manual", "module=http%3Anope");
    assert_eq!(admin.send("POST", "/admin/products", &bad_module, None).await.status, StatusCode::BAD_REQUEST);

    // A client orders.
    client.post("/register", "name=Kim&email=kim%40x.de&password=supersecret1").await;
    assert!(client.page("/").await.contains("11,90 €"));
    assert!(!client.page("/").await.contains("webnoobs admin"), "no hint once there is an admin");
    assert!(client.page("/order/1").await.contains("Zahlungspflichtig bestellen"));
    assert_eq!(client.post("/order/1", "").await, "/invoices/1");
    let invoice = client.page("/invoices/1").await;
    for expected in [
        "RE-00001", "Acme Hosting", "Umsatzsteuer 19 %", "1,90 €", "10,00 €", "IBAN DE00", "Verwendungszweck: RE-00001",
        "<li>10 GB</li>", "<li>2 Domains</li>", "Leistungszeitraum: ",
    ] {
        assert!(invoice.contains(expected), "invoice lacks {expected}: {invoice}");
    }
    assert!(!invoice.contains("Als bezahlt markieren"), "admin buttons are not for clients");
    // With a service on it, the product keeps its billing cycle (the service keeps its price).
    let yearly = admin.send("POST", "/admin/products/1", &format!("{}&active=1", product.replace("cycle=monthly", "cycle=yearly")), None).await;
    assert!(yearly.status == StatusCode::BAD_REQUEST && yearly.body.contains("Abrechnungszyklus"), "{}", yearly.body);
    assert_eq!(admin.send("POST", "/admin/products/1", &format!("{product}&active=1"), None).await.status, StatusCode::SEE_OTHER, "anything else can still change");

    // Other people's things don't exist for a stranger, and clients can't use admin actions.
    stranger.post("/register", "name=Eve&email=eve%40x.de&password=supersecret1").await;
    for path in ["/invoices/1", "/services/1"] {
        assert_eq!(stranger.status("GET", path).await, StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(stranger.status("POST", "/services/1/cancel").await, StatusCode::NOT_FOUND);
    // Logging out everywhere ends the account's other logins too, and nobody else's.
    let mut phone = Browser::new(&app);
    assert_eq!(phone.post("/login", "email=eve%40x.de&password=supersecret1").await, "/dashboard");
    assert_eq!(stranger.post("/logout/everywhere", "").await, "/login");
    assert_eq!(phone.send("GET", "/dashboard", "", None).await.location, "/login");
    assert_eq!(stranger.send("GET", "/dashboard", "", None).await.location, "/login");
    assert_eq!(client.status("GET", "/dashboard").await, StatusCode::OK);
    assert_eq!(phone.send("POST", "/logout/everywhere", "", Some("http://test")).await.location, "/login", "without a login there is nothing to end");
    assert_eq!(stranger.post("/login", "email=eve%40x.de&password=supersecret1").await, "/dashboard");
    assert_eq!(stranger.status("POST", "/invoices/1/pay/stripe").await, StatusCode::NOT_FOUND);
    for path in ["/admin/invoices/1/paid", "/admin/services/1/create", "/admin/run", "/admin/settings"] {
        assert_eq!(client.status("POST", path).await, StatusCode::FORBIDDEN, "{path}");
    }
    for path in ["/admin", "/admin/invoices", "/admin/clients/1", "/admin/settings", "/admin/emails", "/admin/events"] {
        assert_eq!(client.status("GET", path).await, StatusCode::FORBIDDEN, "{path}");
    }

    // CSRF: a form posted from another site is refused even with a valid session.
    // A browser gets a refusal as a page of the site, with its status; a program gets the bare text.
    let req = Request::builder().uri("/invoices/999").header(header::COOKIE, &admin.cookie).header(header::ACCEPT, "text/html,*/*").header(header::ACCEPT_LANGUAGE, "de");
    let res = admin.router.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let page = String::from_utf8(axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
    assert!(page.contains("class=\"rail\"") && page.contains("Nicht gefunden") && page.contains("Abmelden"), "{page}");
    assert_eq!(admin.send("GET", "/invoices/999", "", None).await.body, "Nicht gefunden");
    let req = Request::builder().uri("/no/such/page").header(header::ACCEPT, "text/html").header(header::ACCEPT_LANGUAGE, "de");
    let res = admin.router.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
    let page = String::from_utf8(axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
    assert!(page.contains("Nicht gefunden") && page.contains("class=\"rail\""), "{page}");
    // The same server under another of its names is no forgery: the request's Host says so.
    for (origin, status) in [("http://127.0.0.1:8080", StatusCode::SEE_OTHER), ("https://evil.example", StatusCode::FORBIDDEN)] {
        let req = Request::builder().method("POST").uri("/lang/de").header(header::HOST, "127.0.0.1:8080").header(header::ORIGIN, origin);
        assert_eq!(admin.router.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap().status(), status, "{origin}");
    }
    let forged = admin.send("POST", "/admin/invoices/1/paid", "", Some("https://evil.example")).await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);

    // Payment activates the service.
    assert_eq!(client.status("POST", "/services/1/cancel").await, StatusCode::BAD_REQUEST, "pending can't be cancelled");
    assert_eq!(admin.post("/admin/invoices/1/paid", "").await, "/invoices/1");
    let service = client.page("/services/1").await;
    assert!(service.contains("aktiv") && service.contains("kündigen"));
    assert!(service.contains("Rechnungen zu diesem Dienst") && service.contains("<a href=\"/invoices/1\">RE-00001</a>"), "the service shows what it was billed with");
    // A term that has begun with its invoice open cannot be "cancelled to" the day it began.
    sqlx::query("UPDATE services SET next_due = date('now', 'localtime', '-1 day') WHERE id = 1").execute(&app.db).await.unwrap();
    let late = client.send("POST", "/services/1/cancel", "", None).await;
    assert!(late.status == StatusCode::BAD_REQUEST && late.body.contains("Periode hat begonnen"), "{}", late.body);
    let page = client.page("/services/1").await;
    assert!(page.contains("Periode hat begonnen") && !page.contains("action=\"/services/1/cancel\""), "a sentence, not a button that is refused");
    sqlx::query("UPDATE services SET next_due = date('now', 'localtime', '+1 month') WHERE id = 1").execute(&app.db).await.unwrap();
    // Nor while the bank is collecting the next term: it is paid for and will run.
    // (The first invoice stands in for that renewal; it is put back as it was.)
    let was: (String, Option<String>) = sqlx::query_as("SELECT v.status, i.period FROM invoices v JOIN invoice_items i ON i.invoice_id = v.id WHERE v.id = 1 AND i.service_id = 1").fetch_one(&app.db).await.unwrap();
    sqlx::query("UPDATE invoice_items SET period = (SELECT next_due FROM services WHERE id = 1) WHERE invoice_id = 1 AND service_id = 1").execute(&app.db).await.unwrap();
    sqlx::query("UPDATE invoices SET status = 'unpaid', sepa_file_id = 5 WHERE id = 1").execute(&app.db).await.unwrap();
    let busy = client.send("POST", "/services/1/cancel", "", None).await;
    assert!(busy.status == StatusCode::BAD_REQUEST && busy.body.contains("bereits per Lastschrift eingezogen"), "{}", busy.body);
    sqlx::query("UPDATE invoices SET status = ?, sepa_file_id = NULL WHERE id = 1").bind(&was.0).execute(&app.db).await.unwrap();
    sqlx::query("UPDATE invoice_items SET period = ? WHERE invoice_id = 1 AND service_id = 1").bind(&was.1).execute(&app.db).await.unwrap();
    client.post("/services/1/cancel", "").await;
    assert!(client.page("/services/1").await.contains("Gekündigt zum"));
    let asked: i64 = sqlx::query_scalar("SELECT count(*) FROM events WHERE event = 'service.cancel_requested'").fetch_one(&app.db).await.unwrap();
    assert_eq!(asked, 1);
    client.post("/services/1/cancel", "").await;
    assert!(client.page("/services/1").await.contains("Gekündigt zum"), "a second click does not withdraw it");
    client.post("/services/1/cancel", "withdraw=1").await;
    assert!(!client.page("/services/1").await.contains("Gekündigt zum"));

    // Admin service actions respect the state machine.
    assert_eq!(admin.status("POST", "/admin/services/1/create").await, StatusCode::BAD_REQUEST);
    admin.post("/admin/services/1/suspend", "").await;
    assert!(client.page("/dashboard").await.contains("gesperrt"));
    admin.post("/admin/services/1/unsuspend", "").await;
    // The admin sets a negotiated price and a later due date by hand; a client cannot.
    let (was_price, was_due): (i64, String) = sqlx::query_as("SELECT price_cents, next_due FROM services WHERE id = 1").fetch_one(&app.db).await.unwrap();
    assert_eq!(client.send("POST", "/admin/services/1/billing", "price=1&next_due=2031-03-01", None).await.status, StatusCode::FORBIDDEN);
    assert_eq!(admin.send("POST", "/admin/services/1/billing", "price=9%2C90&next_due=2031-02-30", None).await.status, StatusCode::BAD_REQUEST);
    // Not onto a term that was invoiced already: it would never be invoiced again.
    let billed: String = sqlx::query_scalar("SELECT period FROM invoice_items WHERE service_id = 1 AND period != ''").fetch_one(&app.db).await.unwrap();
    let again = admin.send("POST", "/admin/services/1/billing", &format!("price=9%2C90&next_due={billed}"), None).await;
    assert!(again.status == StatusCode::BAD_REQUEST && again.body.contains("schon berechnet"), "{}", again.body);
    admin.post("/admin/services/1/billing", "price=9%2C90&next_due=2031-03-01").await;
    // A service set up by hand: the admin writes down how the client gets in.
    assert_eq!(client.send("POST", "/admin/services/1/access", "access=Server%3A+web7.x.de", None).await.status, StatusCode::FORBIDDEN);
    for wrong in ["access=no+colon", "access=_actions%3A+x", "access=%3A+x"] {
        assert_eq!(admin.send("POST", "/admin/services/1/access", wrong, None).await.status, StatusCode::BAD_REQUEST, "{wrong}");
    }
    for _same_twice in 0..2 {
        admin.post("/admin/services/1/access", "access=Server%3A+web7.x.de%3A8443%0D%0A%0D%0ABenutzer%3A+kim").await;
    }
    let told: (i64, i64) = sqlx::query_as("SELECT count(*), coalesce(sum(body LIKE '%web7%'), 0) FROM emails WHERE to_addr = 'kim@x.de' AND subject LIKE '%neue Zugangsdaten%'").fetch_one(&app.db).await.unwrap();
    assert_eq!(told, (1, 0), "the client is told to look, and the details stay out of the mail");
    let details = client.page("/services/1").await;
    assert!(details.contains("<td>web7.x.de:8443</td>") && details.contains("<th scope=\"row\">Benutzer</th><td>kim</td>") && !details.contains("name=\"access\""), "{details}");
    assert!(admin.page("/services/1").await.contains("Server: web7.x.de:8443\nBenutzer: kim") || admin.page("/services/1").await.contains("Benutzer: kim\nServer: web7.x.de:8443"));
    // A password written by hand is shown, but no new one is offered: nothing could make it.
    admin.post("/admin/services/1/access", "access=Password%3A+geheim123").await;
    let by_hand = client.page("/services/1").await;
    assert!(by_hand.contains("geheim123") && !by_hand.contains("/services/1/password"), "{by_hand}");
    assert_eq!(client.status("POST", "/services/1/password").await, StatusCode::NOT_FOUND);
    admin.post("/admin/services/1/access", "access=").await;
    // Invoice numbers never change, so neither does their prefix once there are invoices.
    assert_eq!(admin.send("POST", "/admin/settings", "invoice_prefix=R2027-", None).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(admin.send("POST", "/admin/settings", "invoice_prefix=RE-&company_name=Acme+Hosting", None).await.status, StatusCode::SEE_OTHER);
    // The admin hands a service to another module, but only to one that exists.
    assert_eq!(client.send("POST", "/admin/services/1/module", "module=manual", None).await.status, StatusCode::FORBIDDEN);
    assert_eq!(admin.send("POST", "/admin/services/1/module", "module=http%3Anowhere", None).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(admin.post("/admin/services/1/module", "module=manual").await, "/services/1");
    assert!(admin.page("/services/1").await.contains("action=\"&#x2f;admin&#x2f;services&#x2f;1&#x2f;module\"") || admin.page("/services/1").await.contains("/admin/services/1/module"));
    assert!(!client.page("/services/1").await.contains("services/1/module"));
    let set = admin.page("/services/1").await;
    assert!(set.contains("9,90") && set.contains("01.03.2031") && set.contains("value=\"9.90\""), "{set}");
    admin.post("/admin/services/1/billing", &format!("price={}.{:02}&next_due={was_due}", was_price / 100, was_price % 100)).await;

    // Actions a module offers to the client show up as buttons; nothing else can be invoked.
    sqlx::query(r#"UPDATE services SET data = '{"Login":"u1","_actions":[{"name":"restart","label":"Restart"},{"name":"add-domain","label":"Add a domain","ask":"Domain"}]}' WHERE id = 1"#)
        .execute(&app.db).await.unwrap();
    let service = client.page("/services/1").await;
    assert!(service.contains("/services/1/action/restart") && service.contains("Domain hinzufügen") && !service.contains("_actions"));
    assert_eq!(client.post("/services/1/action/add-domain", "input=shop.example.com").await, "/services/1");
    assert_eq!(client.send("POST", "/services/1/action/format-disk", "input=", None).await.status, StatusCode::NOT_FOUND);
    assert_eq!(stranger.send("POST", "/services/1/action/restart", "input=", None).await.status, StatusCode::NOT_FOUND);
    assert!(admin.page("/admin/log").await.contains("add-domain shop.example.com"));

    // Tickets.
    assert_eq!(client.post("/tickets", "subject=Hilfe&body=Geht+nicht").await, "/tickets/1");
    assert_eq!(stranger.status("GET", "/tickets/1").await, StatusCode::NOT_FOUND);
    assert_eq!(stranger.send("POST", "/tickets/1", "body=Hi", None).await.status, StatusCode::NOT_FOUND);
    admin.post("/tickets/1", "body=Schon+erledigt").await;
    // Who on the team has a ticket: taken, shown in the list and on the ticket, and handed back.
    let ticket: i64 = sqlx::query_scalar("SELECT max(id) FROM tickets").fetch_one(&app.db).await.unwrap();
    assert_eq!(client.status("POST", &format!("/admin/tickets/{ticket}/assign")).await, StatusCode::FORBIDDEN);
    assert!(admin.page(&format!("/tickets/{ticket}")).await.contains("Dieses Ticket liegt noch bei niemandem."));
    assert!(!client.page(&format!("/tickets/{ticket}")).await.contains("/assign"), "clients do not see who has it");
    admin.post(&format!("/admin/tickets/{ticket}/assign"), "").await;
    let (taken, listed) = (admin.page(&format!("/tickets/{ticket}")).await, admin.page("/admin/tickets").await);
    // The overview counts the open tickets nobody took, once somebody took one (else it equals "open tickets").
    sqlx::query("UPDATE tickets SET status = 'open' WHERE id = ?").bind(ticket).execute(&app.db).await.unwrap();
    assert!(!admin.page("/admin").await.contains("offene Tickets ohne Bearbeiter"), "the only open ticket is taken");
    sqlx::query("INSERT INTO tickets (user_id, subject) VALUES (2, 'Zweites')").execute(&app.db).await.unwrap();
    assert!(admin.page("/admin").await.contains("<strong>1</strong>offene Tickets ohne Bearbeiter"));
    sqlx::query("DELETE FROM tickets WHERE subject = 'Zweites'").execute(&app.db).await.unwrap();
    assert!(taken.contains("Dieses Ticket liegt bei Boss.") && taken.contains("Ticket wieder abgeben") && listed.contains("<td>Boss</td>") && listed.contains("Von mir übernommen:"), "{taken}");
    admin.post(&format!("/admin/tickets/{ticket}/assign"), "").await;
    assert!(admin.page(&format!("/tickets/{ticket}")).await.contains("Ich übernehme dieses Ticket"));
    assert!(!admin.page("/admin/tickets").await.contains("Von mir übernommen:"));
    assert_eq!(admin.status("POST", "/admin/tickets/999/assign").await, StatusCode::NOT_FOUND);
    // Whoever leaves the team gives their tickets back; a changed password does not.
    admin.post(&format!("/admin/tickets/{ticket}/assign"), "").await;
    let with = "SELECT count(*) FROM tickets WHERE assigned_to IS NOT NULL";
    sqlx::query("UPDATE users SET password_hash = password_hash || '' WHERE id = 1").execute(&app.db).await.unwrap();
    assert_eq!(sqlx::query_scalar::<_, i64>(with).fetch_one(&app.db).await.unwrap(), 1);
    sqlx::query("UPDATE users SET is_admin = 0 WHERE id = 1").execute(&app.db).await.unwrap();
    assert_eq!(sqlx::query_scalar::<_, i64>(with).fetch_one(&app.db).await.unwrap(), 0);
    sqlx::query("UPDATE users SET is_admin = 1 WHERE id = 1").execute(&app.db).await.unwrap();
    // A closed account (no password) gives them back too.
    sqlx::query("INSERT INTO users (email, name, password_hash, is_support) VALUES ('gone@x.de', 'Gone', 'x', 1)").execute(&app.db).await.unwrap();
    sqlx::query("UPDATE tickets SET assigned_to = (SELECT id FROM users WHERE email = 'gone@x.de') WHERE id = ?").bind(ticket).execute(&app.db).await.unwrap();
    assert_eq!(sqlx::query_scalar::<_, i64>(with).fetch_one(&app.db).await.unwrap(), 1);
    sqlx::query("UPDATE users SET password_hash = '' WHERE email = 'gone@x.de'").execute(&app.db).await.unwrap();
    assert_eq!(sqlx::query_scalar::<_, i64>(with).fetch_one(&app.db).await.unwrap(), 0);
    sqlx::query("DELETE FROM users WHERE email = 'gone@x.de'").execute(&app.db).await.unwrap();
    // An internal note: the team sees it, the client does not, no mail, and the ticket stays answered.
    let mails: i64 = sqlx::query_scalar("SELECT count(*) FROM emails").fetch_one(&app.db).await.unwrap();
    admin.post("/tickets/1", "body=Kunde+zahlt+nie&internal=1").await;
    assert!(admin.page("/tickets/1").await.contains("Kunde zahlt nie"));
    assert!(!client.page("/tickets/1").await.contains("Kunde zahlt nie") && !client.page("/tickets/1").await.contains("name=\"internal\""));
    assert_eq!(mails, sqlx::query_scalar::<_, i64>("SELECT count(*) FROM emails").fetch_one(&app.db).await.unwrap());
    // A client who sends the tick box along writes an ordinary message.
    client.post("/tickets/1", "body=Nachfrage&internal=1").await;
    assert!(client.page("/tickets/1").await.contains("Nachfrage"));
    admin.post("/tickets/1", "body=Antwort").await;
    let ticket = client.page("/tickets/1").await;
    assert!(ticket.contains("beantwortet") && ticket.contains("Boss (Support)"));
    client.post("/tickets/1", "body=Danke&close=1").await;
    assert!(admin.page("/admin/tickets?status=closed").await.contains("#1 Hilfe"));
    assert!(!admin.page("/admin/tickets?status=open").await.contains("#1 Hilfe"));

    // Manual invoice and cancelling it.
    assert_eq!(admin.post("/admin/clients/2/invoice", "description=Einrichtung&amount=49").await, "/invoices/2");
    assert!(admin.page("/invoices/2").await.contains("Als bezahlt markieren"));
    // A reminder by hand: one more mail with the invoice, only while it is unpaid.
    let mails = || async { sqlx::query_scalar::<_, i64>("SELECT count(*) FROM emails WHERE subject LIKE '%RE-00002%'").fetch_one(&app.db).await.unwrap() };
    let before = mails().await;
    assert!(admin.page("/invoices/2").await.contains("/admin/invoices/2/remind"));
    assert_eq!(admin.post("/admin/invoices/2/remind", "").await, "/invoices/2");
    assert_eq!(mails().await, before + 1);
    assert_eq!(client.send("POST", "/admin/invoices/2/remind", "", None).await.status, StatusCode::FORBIDDEN);
    admin.post("/admin/invoices/2/cancel", "").await;
    assert_eq!(admin.send("POST", "/admin/invoices/2/remind", "", None).await.status, StatusCode::NOT_FOUND, "cancelled");
    let cancelled = client.page("/invoices/2").await;
    assert!(cancelled.contains("storniert") && cancelled.contains("Storniert durch") && cancelled.contains("RE-00003"));
    let document = client.page("/invoices/3").await;
    assert!(document.contains("Stornorechnung RE-00003") && document.contains("-49,00 €") && !document.contains("Bezahlen per"));
    assert_eq!(admin.status("POST", "/admin/invoices/3/paid").await, StatusCode::SEE_OTHER, "no-op on a cancellation document");
    assert!(client.page("/invoices/3").await.contains("Stornorechnung"));

    // Products that ask a question and carry a setup fee; the admin orders one for the client.
    admin.post("/admin/products", "name=Domain+.de&description=&price=12&cycle=yearly&module=manual&ask=Domain&setup=5").await;
    let order_page = client.page("/order/2").await;
    assert!(order_page.contains("name=\"label\"") && order_page.contains("17,00 €"));
    assert_eq!(client.send("POST", "/order/2", "label=+", None).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(admin.post("/admin/clients/2/order", "product_id=2&label=example.org").await, "/invoices/4");
    let invoice = client.page("/invoices/4").await;
    assert!(invoice.contains("Domain .de – example.org") && invoice.contains("Einrichtungsgebühr"));
    // A reset link asked for before the admin corrects the address must not work afterwards.
    sqlx::query("INSERT INTO password_resets (token_hash, user_id, expires_at) VALUES ('h', 2, datetime('now', '+1 hour'))").execute(&app.db).await.unwrap();
    admin.post("/admin/clients/2", "name=Kim&email=kim%40x.de&company=&address=").await;
    let resets = || async { sqlx::query_scalar::<_, i64>("SELECT count(*) FROM password_resets WHERE user_id = 2").fetch_one(&app.db).await.unwrap() };
    assert_eq!(resets().await, 1, "saving without a new address ends nothing");
    sqlx::query("UPDATE users SET verify_hash = 'welcome' WHERE id = 2").execute(&app.db).await.unwrap();
    let open: Vec<(String, i64, String)> = sqlx::query_as("SELECT token, user_id, expires_at FROM sessions WHERE user_id = 2").fetch_all(&app.db).await.unwrap();
    admin.post("/admin/clients/2", "name=Kim&email=kim2%40x.de&company=&address=").await;
    assert_eq!(resets().await, 0, "a corrected address ends the reset links that went to the old one");
    assert_eq!(client.post("/profile", "").await, "/login", "and the sessions of whoever came in through it");
    let link: String = sqlx::query_scalar("SELECT verify_hash FROM users WHERE id = 2").fetch_one(&app.db).await.unwrap();
    assert_eq!(link, "", "and the welcome link that went there");
    admin.post("/admin/clients/2", "name=Kim&email=kim%40x.de&company=&address=").await;
    // The journey goes on as Kim.
    for (token, user, until) in open {
        sqlx::query("INSERT INTO sessions (token, user_id, expires_at) VALUES (?, ?, ?)").bind(token).bind(user).bind(until).execute(&app.db).await.unwrap();
    }
    let taken = admin.send("POST", "/admin/clients/2", "name=Kim&email=eve%40x.de&company=&address=", None).await;
    assert_eq!(taken.status, StatusCode::BAD_REQUEST);
    let log = admin.page("/admin/log").await;
    assert!(log.contains("Invoice RE-00001 paid (manual)") && log.contains("Boss"), "the log is in the install's language");
    // The log can be searched: by what happened (any case) or by who did it.
    let found = admin.page("/admin/log?q=re-00001+PAID").await;
    assert!(found.contains("Invoice RE-00001 paid (manual)") && !found.contains("Client #2 edited") && found.contains("value=\"re-00001 PAID\""));
    assert!(admin.page("/admin/log?q=boss").await.contains("Client #2 edited"));
    assert!(!admin.page("/admin/log?q=no-such-thing").await.contains("RE-00001"));
    // Umlauts too, whatever their case.
    crate::log(&app.db, None, "Ärger mit der Überweisung").await.unwrap();
    for q in ["%C3%A4rger", "%C3%9CBERWEISUNG"] {
        assert!(admin.page(&format!("/admin/log?q={q}")).await.contains("Ärger mit der Überweisung"), "{q}");
    }
    sqlx::query("DELETE FROM activity WHERE text LIKE '%rger mit der%'").execute(&app.db).await.unwrap();

    // Small business (§ 19 UStG): new invoices carry no VAT and say why; old ones keep theirs.
    admin.post("/admin/settings", "small_business=1").await;
    assert!(admin.page("/admin/settings").await.contains("Kleinunternehmerregelung"));
    assert!(client.page("/").await.contains("§ 19 UStG"));
    assert_eq!(client.post("/order/1", "").await, "/invoices/5");
    let invoice = client.page("/invoices/5").await;
    assert!(invoice.contains("Gemäß § 19 UStG wird keine Umsatzsteuer berechnet.") && !invoice.contains("Umsatzsteuer 19 %"));
    assert!(client.page("/invoices/1").await.contains("Umsatzsteuer 19 %"));
    admin.post("/admin/settings", "small_business=0").await;

    // Shop categories and promo codes through the pages.
    admin.post("/admin/products/2", "name=Domain+.de&description=&price=12&cycle=yearly&module=manual&ask=Domain&setup=5&category=Domains&active=1").await;
    assert!(client.page("/").await.contains("<h2>Domains</h2>"));
    assert!(!client.page("/order/1").await.contains("name=\"promo\""), "no field while there are no codes");
    admin.post("/admin/promos", "code=hallo10&percent=10&max_uses=").await;
    assert_eq!(admin.send("POST", "/admin/promos", "code=HALLO10&percent=10", None).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(admin.send("POST", "/admin/promos", "code=x&percent=0", None).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(admin.send("POST", "/admin/promos", "code=x&percent=5&valid_until=31.01.2027", None).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(admin.send("POST", "/admin/promos", "code=x&percent=5&valid_until=2027-02-30", None).await.status, StatusCode::BAD_REQUEST);
    admin.post("/admin/promos", "code=alt&percent=5&valid_until=2020-01-31").await;
    let promos = admin.page("/admin/promos").await;
    assert!(promos.contains("31.01.2020") && promos.contains("abgelaufen"), "{promos}");
    assert!(admin.page("/admin/promos").await.contains("HALLO10"));
    assert!(client.page("/order/1").await.contains("name=\"promo\""));
    let unknown = client.send("POST", "/order/1", "promo=nope", None).await;
    assert!(unknown.status == StatusCode::BAD_REQUEST && unknown.body.contains("nicht gültig"));
    admin.post("/admin/promos/HALLO10/toggle", "").await;
    assert_eq!(client.send("POST", "/order/1", "promo=hallo10", None).await.status, StatusCode::BAD_REQUEST, "switched off");
    // The button sets what it says: "Switch off" a second time (a page left open) leaves it off.
    admin.post("/admin/promos/HALLO10/toggle", "").await;
    assert_eq!(client.send("POST", "/order/1", "promo=hallo10", None).await.status, StatusCode::BAD_REQUEST, "still off");
    assert!(admin.page("/admin/promos").await.contains("name=\"on\""));
    admin.post("/admin/promos/HALLO10/toggle", "on=1").await;

    // Refund: a paid invoice gets its cancellation document too and drops out of the income.
    assert_eq!(client.status("POST", "/admin/invoices/4/refund").await, StatusCode::FORBIDDEN);
    admin.post("/admin/invoices/4/paid", "").await;
    assert!(admin.page("/invoices/4").await.contains("Rechnung stornieren und erstatten"));
    admin.post("/admin/invoices/4/refund", "").await;
    let refunded = client.page("/invoices/4").await;
    assert!(refunded.contains("Storniert durch") && refunded.contains("die Zahlung wird erstattet"));
    assert!(!refunded.contains("storniert</span> am "), "the day of the payment is not the day of the cancellation");
    let received: i64 = sqlx::query_scalar("SELECT sum(total_cents) FROM invoices WHERE status = 'paid'").fetch_one(&app.db).await.unwrap();
    assert_eq!(received, 1190, "only invoice 1 still counts as paid");

    // Reports, the bookkeeping CSV and the client's own data export.
    assert!(admin.page("/admin/reports").await.contains(".csv"));
    let month: String = sqlx::query_scalar("SELECT strftime('%Y-%m', 'now', 'localtime')").fetch_one(&app.db).await.unwrap();
    // Informal German is German too: semicolons and decimal commas.
    admin.post("/lang/de-du", "").await;
    assert!(admin.page(&format!("/admin/reports/{month}.csv")).await.contains(";10,00;19,00;1,90;11,90;"));
    admin.post("/lang/de", "").await;
    let csv = admin.page(&format!("/admin/reports/{month}.csv")).await;
    assert!(csv.contains("\"Nummer\";\"Datum\"") && csv.contains("\"RE-00001\";") && csv.contains(";10,00;19,00;1,90;11,90;\"bezahlt\""), "{csv}");
    assert!(csv.contains("-49,00;\"storniert\";\"\";\"\";\"RE-00002\""), "{csv}");
    assert_eq!(client.status("GET", &format!("/admin/reports/{month}.csv")).await, StatusCode::FORBIDDEN);
    assert_eq!(super::admin::csv_cell("=1+1 \"x\""), "\"'=1+1 \"\"x\"\"\"");
    // What a module keeps under a "_" key is not the client's to read, in the export either.
    sqlx::query("UPDATE services SET data = '{\"Login\":\"kim\",\"_internal\":\"s3cret-id\"}' WHERE id = 1").execute(&app.db).await.unwrap();
    let export: serde_json::Value = serde_json::from_str(&client.page("/profile/export").await).unwrap();
    assert!(export["account"]["language"].is_string() && export["cancellation_statements"].is_array(), "{export}");
    assert!(export["services"].to_string().contains("kim") && !export.to_string().contains("s3cret-id"), "{}", export["services"]);
    assert_eq!(export["profile"]["email"], "kim@x.de");
    assert_eq!(export["invoices"].as_array().unwrap().len(), 6);
    assert!(export["my_ticket_messages"].to_string().contains("Geht nicht") && !export.to_string().contains("Schon erledigt"));

    // The JSON API: bearer token made in the admin area.
    let mut script = Browser::new(&app);
    assert_eq!(script.status("GET", "/api/v1/invoices").await, StatusCode::UNAUTHORIZED);
    assert_eq!(client.send("POST", "/admin/api", "name=x", None).await.status, StatusCode::FORBIDDEN);
    let made = admin.send("POST", "/admin/api", "name=Monitoring", Some("http://test")).await;
    script.bearer = made.body.split("id=\"new-token\">").nth(1).unwrap().split('<').next().unwrap().to_owned();
    assert_eq!(script.bearer.len(), 64);
    // What the framework refuses by itself is answered in JSON too, as docs/api.md promises.
    let refused = script.send("GET", "/api/v1/invoices?page=abc", "", None).await;
    assert!(refused.status == StatusCode::BAD_REQUEST && serde_json::from_str::<serde_json::Value>(&refused.body).is_ok_and(|v| v["error"].is_string()), "{}", refused.body);
    for (method, path, status) in [("GET", "/api/v1/nope", StatusCode::NOT_FOUND), ("DELETE", "/api/v1/clients", StatusCode::METHOD_NOT_ALLOWED)] {
        let refused = script.send(method, path, "", None).await;
        assert!(refused.status == status && refused.body.starts_with("{\"error\":\""), "{method} {path}: {} {}", refused.status, refused.body);
    }
    let unpaid: serde_json::Value = serde_json::from_str(&script.page("/api/v1/invoices?status=unpaid&client=2").await).unwrap();
    assert_eq!(unpaid["rows"][0]["number"], "RE-00005");
    assert_eq!(unpaid["rows"][0]["total_cents"], 1190);
    // Credit through the API: booked, taken out again, never below zero, only for clients that exist.
    let credit = script.send("POST", "/api/v1/clients/2/credit", r#"{"cents": 500, "note": "Prepaid"}"#, None).await;
    assert_eq!((credit.status, credit.body.as_str()), (StatusCode::OK, r#"{"client_id":2,"credit_cents":500}"#));
    assert_eq!(script.send("POST", "/api/v1/clients/2/credit", r#"{"cents": -501, "note": "x"}"#, None).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(script.send("POST", "/api/v1/clients/2/credit", r#"{"cents": 5, "note": " "}"#, None).await.status, StatusCode::BAD_REQUEST);
    for huge in [i64::MAX, i64::MIN, 100_000_001] {
        assert_eq!(script.send("POST", "/api/v1/clients/2/credit", &format!(r#"{{"cents": {huge}, "note": "x"}}"#), None).await.status, StatusCode::BAD_REQUEST, "{huge}");
    }
    assert_eq!(script.send("POST", "/api/v1/clients/999/credit", r#"{"cents": 5, "note": "x"}"#, None).await.status, StatusCode::NOT_FOUND);
    // A closed account ('' = no password) takes no credit.
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM users WHERE id = 2").fetch_one(&app.db).await.unwrap();
    sqlx::query("UPDATE users SET password_hash = '' WHERE id = 2").execute(&app.db).await.unwrap();
    assert!(script.send("POST", "/api/v1/clients/2/credit", r#"{"cents": 5, "note": "x"}"#, None).await.body.contains("closed"));
    sqlx::query("UPDATE users SET password_hash = ? WHERE id = 2").bind(hash).execute(&app.db).await.unwrap();
    assert!(script.page("/api/v1/clients/2/credit").await.ends_with(r#""credit_cents":500}"#));
    assert_eq!(script.status("GET", "/api/v1/clients/999/credit").await, StatusCode::NOT_FOUND);
    assert!(script.send("POST", "/api/v1/clients/2/credit", r#"{"cents": -500, "note": "Back out"}"#, None).await.body.ends_with(r#""credit_cents":0}"#));
    sqlx::query("DELETE FROM credits WHERE user_id = 2").execute(&app.db).await.unwrap();
    let paid = script.send("POST", "/api/v1/invoices/5/paid", "", None).await;
    assert_eq!((paid.status, paid.body.as_str()), (StatusCode::OK, r#"{"id":5,"status":"paid"}"#));
    // A client made through the API: no password, so no login until they set one.
    let made = script.send("POST", "/api/v1/clients", r#"{"name": "Ada", "email": "ada@x.de", "country": "at"}"#, None).await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.body);
    let ada: i64 = serde_json::from_str::<serde_json::Value>(&made.body).unwrap()["client_id"].as_i64().unwrap();
    assert_eq!(sqlx::query_scalar::<_, String>("SELECT country FROM users WHERE id = ?").bind(ada).fetch_one(&app.db).await.unwrap(), "AT");
    for bad in [r#"{"name": "Ada", "email": "ada@x.de"}"#, r#"{"name": "", "email": "b@x.de"}"#, r#"{"name": "B", "email": "nope"}"#, r#"{"name": "B", "email": "b@x.de", "country": "Austria"}"#, r#"{"name": "B", "email": "b@x.de", "lang": "xx"}"#] {
        assert_eq!(script.send("POST", "/api/v1/clients", bad, None).await.status, StatusCode::BAD_REQUEST, "{bad}");
    }
    assert_eq!(stranger.send("POST", "/api/v1/clients", r#"{"name": "C", "email": "c@x.de"}"#, None).await.status, StatusCode::UNAUTHORIZED);
    for name in ["Two\\nlines".to_owned(), "n".repeat(101)] {
        let refused = script.send("POST", "/api/v1/clients", &format!(r#"{{"name": "{name}", "email": "n@x.de"}}"#), None).await;
        assert!(refused.status == StatusCode::BAD_REQUEST && refused.body.contains("one line"), "{name}");
    }
    assert_eq!(script.send("POST", "/api/v1/clients", &format!(r#"{{"name": "L", "email": "{}@x.de"}}"#, "l".repeat(250)), None).await.status, StatusCode::BAD_REQUEST, "an address longer than mail allows");
    assert_eq!(script.send("POST", "/api/v1/clients", &format!(r#"{{"name": "V", "email": "v@x.de", "vat_id": "{}"}}"#, "1".repeat(31)), None).await.status, StatusCode::BAD_REQUEST, "as the profile form");
    assert!(matches!(crate::auth::check_login(&app, "ada@x.de", "api", "").await.unwrap(), crate::auth::Login::Wrong));
    let too_much = script.send("POST", "/api/v1/invoices/5/refund-part", r#"{"cents": 1191, "reason": "Outage"}"#, None).await;
    assert!(too_much.status == StatusCode::BAD_REQUEST && too_much.body.contains("error"), "{}", too_much.body);
    let part = script.send("POST", "/api/v1/invoices/5/refund-part", r#"{"cents": 300, "reason": "Outage"}"#, None).await;
    assert_eq!((part.status, part.body.as_str()), (StatusCode::OK, r#"{"document_id":7,"id":5,"money_sent":false}"#));
    // Lists name the documents instead of calling them cancelled.
    for list in [client.page("/dashboard").await, admin.page("/admin/invoices").await, admin.page("/admin/clients/2").await] {
        assert!(list.contains("Rechnungskorrektur") && list.contains("Stornorechnung"), "{list}");
    }
    let wrong_state = script.send("POST", "/api/v1/services/1/create", "", None).await;
    assert!(wrong_state.status == StatusCode::BAD_REQUEST && wrong_state.body.starts_with(r#"{"error":"#), "{}", wrong_state.body);
    // The same through the API, for monitoring: the client reads it, the team's own accounts get none.
    let opened = script.send("POST", "/api/v1/tickets", r#"{"client_id": 2, "subject": "Platte fast voll", "message": "Noch 3 % frei."}"#, None).await;
    let opened = serde_json::from_str::<serde_json::Value>(&opened.body).unwrap()["ticket_id"].as_i64().expect(&opened.body);
    assert!(client.page(&format!("/tickets/{opened}")).await.contains("Noch 3 % frei."));
    assert_eq!(script.send("POST", "/api/v1/tickets", r#"{"client_id": 1, "subject": "x", "message": "y"}"#, None).await.status, StatusCode::NOT_FOUND);
    assert_eq!(script.send("POST", "/api/v1/tickets", r#"{"client_id": 2, "subject": " ", "message": "y"}"#, None).await.status, StatusCode::BAD_REQUEST);
    let reply = format!("/api/v1/tickets/{opened}/reply");
    assert_eq!(script.send("POST", &reply, r#"{"message": "Wieder 40 % frei.", "close": true}"#, None).await.body, format!(r#"{{"status":"closed","ticket_id":{opened}}}"#));
    assert!(client.page(&format!("/tickets/{opened}")).await.contains("Wieder 40 % frei."));
    let read: serde_json::Value = serde_json::from_str(&script.page(&format!("/api/v1/tickets/{opened}")).await).unwrap();
    assert!(read["status"] == "closed" && read["messages"][0]["body"] == "Noch 3 % frei." && read["messages"][1]["from_client"] == false && read["messages"].as_array().unwrap().len() == 2, "{read}");
    let first: serde_json::Value = serde_json::from_str(&script.page("/api/v1/tickets/1").await).unwrap();
    assert!(first["messages"][0]["from_client"] == true && first["messages"][0]["body"] == "Geht nicht", "{first}");
    // A note among staff is marked, so a program does not take it for an answer the client got.
    sqlx::query("INSERT INTO ticket_messages (ticket_id, user_id, body, internal) VALUES (1, 1, 'note', 1)").execute(&app.db).await.unwrap();
    let noted: serde_json::Value = serde_json::from_str(&script.page("/api/v1/tickets/1").await).unwrap();
    let messages = noted["messages"].as_array().unwrap();
    assert!(messages.last().unwrap()["internal"] == true && messages[0]["internal"] == false, "{noted}");
    assert_eq!(script.status("GET", "/api/v1/tickets/999").await, StatusCode::NOT_FOUND);
    assert_eq!(script.send("POST", &reply, r#"{"message": " "}"#, None).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(script.send("POST", "/api/v1/tickets/999/reply", r#"{"message": "x"}"#, None).await.status, StatusCode::NOT_FOUND);
    assert_eq!(script.status("POST", "/api/v1/invoices/999/paid").await, StatusCode::NOT_FOUND);
    let one: serde_json::Value = serde_json::from_str(&script.page("/api/v1/invoices/5").await).unwrap();
    assert!(one["status"] == "paid" && one["items"][0]["amount_cents"].as_i64() > Some(0) && one["items"][0]["description"].is_string(), "{one}");
    assert_eq!(script.status("GET", "/api/v1/invoices/999").await, StatusCode::NOT_FOUND);
    assert_eq!(script.status("POST", "/api/v1/invoices/5/cancel").await, StatusCode::BAD_REQUEST, "a paid invoice is not cancelled, and the answer says so");
    assert!(script.page("/api/v1/clients").await.contains("kim@x.de") && script.page("/api/v1/products").await.contains("Web S"));
    let kim: serde_json::Value = serde_json::from_str(&script.page("/api/v1/clients/2").await).unwrap();
    assert!(kim["email"] == "kim@x.de" && kim["credit_cents"].is_i64() && kim.get("password_hash").is_none(), "{kim}");
    assert_eq!(script.status("GET", "/api/v1/clients/999").await, StatusCode::NOT_FOUND);
    for path in ["/api/v1/services?status=active", "/api/v1/tickets"] {
        script.page(path).await;
    }
    // A token that may only read: lists yes, changes no.
    let mut watcher = Browser::new(&app);
    let made = admin.send("POST", "/admin/api", "name=Statistics&read_only=1", Some("http://test")).await;
    watcher.bearer = made.body.split("id=\"new-token\">").nth(1).unwrap().split('<').next().unwrap().to_owned();
    assert!(watcher.page("/api/v1/clients").await.contains("kim@x.de"));
    assert_eq!(watcher.status("HEAD", "/api/v1/clients").await, StatusCode::OK, "HEAD only looks too");
    // Service logins are not for a token that only watches.
    sqlx::query("UPDATE services SET data = '{\"Password\":\"hunter2secret\"}' WHERE id = 1").execute(&app.db).await.unwrap();
    assert!(script.page("/api/v1/services").await.contains("hunter2secret"));
    let seen = watcher.page("/api/v1/services").await;
    assert!(seen.contains("\"data\":\"{}\"") && !seen.contains("hunter2secret"), "{seen}");
    assert!(script.page("/api/v1/services/1").await.contains("hunter2secret") && !watcher.page("/api/v1/services/1").await.contains("hunter2secret"));
    let refused = watcher.send("POST", "/api/v1/invoices/5/cancel", "", None).await;
    assert!(refused.status == StatusCode::FORBIDDEN && refused.body.contains("may only read"), "{}", refused.body);
    assert_eq!(watcher.send("POST", "/api/v1/services/1/suspend", "", None).await.status, StatusCode::FORBIDDEN);
    assert!(admin.page("/admin/api").await.contains("Statistics <span class=\"muted\">("));
    sqlx::query("DELETE FROM api_tokens WHERE read_only").execute(&app.db).await.unwrap();
    let token_id: i64 = sqlx::query_scalar("SELECT id FROM api_tokens").fetch_one(&app.db).await.unwrap();
    admin.post(&format!("/admin/api/{token_id}/delete"), "").await;
    assert_eq!(script.status("GET", "/api/v1/invoices").await, StatusCode::UNAUTHORIZED, "deleted tokens stop working");

    // The client list as a file: what the import reads, without the team; only for admins.
    assert!(admin.page("/admin/clients").await.contains("/admin/clients.csv") && admin.page("/admin/services").await.contains("/admin/services.csv"));
    let csv = admin.page("/admin/clients.csv").await;
    assert!(csv.starts_with("\u{feff}email,name,company,address,vat_id,country,lang\r\n") && csv.contains("\"kim@x.de\""), "{csv}");
    assert!(!csv.contains("boss@x.de"), "the team is left out");
    assert_eq!(client.status("GET", "/admin/clients.csv").await, StatusCode::FORBIDDEN);
    let again = crate::import::run(&app, "clients", &csv).await.unwrap();
    assert!(again.starts_with("clients: 0 imported") && !again.contains(" 0 already"), "everybody in the file is here already: {again}");
    // The same for the running services; a second installation would take the file as it is.
    let csv = admin.page("/admin/services.csv").await;
    assert!(csv.starts_with("\u{feff}email,product,label,price,next_due\r\n\"kim@x.de\",\"Web S\","), "{csv}");
    assert_eq!(client.status("GET", "/admin/services.csv").await, StatusCode::FORBIDDEN);
    let again = crate::import::run(&app, "services", &csv).await.unwrap();
    assert!(again.starts_with("services: 0 imported") && !again.contains(" 0 already"), "{again}");

    // Legal pages are linked everywhere, and ordering needs consent to them.
    admin.post("/admin/settings", "legal_links=Impressum+https%3A%2F%2Fx.de%2Fimpressum%0D%0AAGB+und+Widerruf+https%3A%2F%2Fx.de%2Fagb").await;
    let order_page = client.page("/order/1").await;
    assert!(order_page.contains("name=\"accept\"") && order_page.contains(">AGB und Widerruf</a>"));
    assert_eq!(client.send("POST", "/order/1", "", None).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(client.post("/order/1", "accept=1").await, "/invoices/8");
    admin.post("/admin/settings", "legal_links=").await;

    // Languages: English for an English browser, and the switch overrides the browser.
    let mut tourist = Browser::new(&app);
    tourist.accept_language = "en-GB,en;q=0.9";
    let home = tourist.page("/").await;
    assert!(home.contains("Log in") && home.contains("€11.90") && home.contains("lang=\"en\""));
    assert_eq!(tourist.send("POST", "/lang/de", "", Some("http://test")).await.status, StatusCode::SEE_OTHER);
    assert!(tourist.page("/").await.contains("Anmelden"));
    assert_eq!(admin.status("GET", "/admin/reports/2026-1%22.csv").await, StatusCode::NOT_FOUND);
    // German with "du": only the texts that differ, the rest and the formats come from German.
    let mut buddy = Browser::new(&app);
    buddy.send("POST", "/lang/de-du", "", Some("http://test")).await;
    buddy.post("/register", "name=Jo&email=jo%40x.de&password=supersecret1").await;
    let dashboard = buddy.page("/dashboard").await;
    assert!(dashboard.contains("Du hast noch keine Dienste.") && dashboard.contains("Abmelden") && dashboard.contains("<html lang=\"de\">"));
    let welcome: String = sqlx::query_scalar("SELECT body FROM emails WHERE to_addr = 'jo@x.de'").fetch_one(&app.db).await.unwrap();
    assert!(welcome.contains("dein Kundenkonto"), "{welcome}");

    // With mail delivery set up, a new account confirms its address before it can order.
    admin.post("/admin/settings", "mail_from=billing%40x.de").await;
    assert!(buddy.page("/dashboard").await.contains("Bitte bestätige zuerst deine E-Mail-Adresse"));
    assert_eq!(buddy.send("POST", "/order/1", "", None).await.status, StatusCode::BAD_REQUEST);
    buddy.post("/verify", "").await;
    let mail: String = sqlx::query_scalar("SELECT body FROM emails WHERE to_addr = 'jo@x.de' ORDER BY id DESC").fetch_one(&app.db).await.unwrap();
    let link = mail.split("http://test").nth(1).unwrap().split_whitespace().next().unwrap().to_owned();
    assert_eq!(buddy.send("GET", "/verify/0000", "", None).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(buddy.send("GET", &link, "", None).await.location, "/dashboard");
    assert!(!buddy.page("/dashboard").await.contains("E-Mail-Adresse"));
    assert_eq!(buddy.send("GET", &link, "", None).await.status, StatusCode::BAD_REQUEST, "the link works once");
    assert_eq!(buddy.send("POST", "/order/1", "", Some("http://test")).await.status, StatusCode::SEE_OTHER);

    // Changing the email address: the new one proves itself through a link, then replaces the old one.
    let wrong = buddy.send("POST", "/profile/email", "email=jo2%40x.de&current=nope", None).await;
    assert!(wrong.body.contains("stimmt nicht"));
    assert!(buddy.send("POST", "/profile/email", "email=kim%40x.de&current=supersecret1", None).await.body.contains("schon registriert"));
    let asked = buddy.send("POST", "/profile/email", "email=jo2%40x.de&current=supersecret1", None).await;
    assert!(asked.body.contains("Link an jo2@x.de geschickt"));
    // Right away again, for somebody else's address: refused, and no mail goes there.
    assert!(buddy.send("POST", "/profile/email", "email=victim%40x.de&current=supersecret1", None).await.body.contains("gerade erst einen Link"));
    assert!(buddy.page("/profile").await.contains("Adresse auf jo2@x.de wartet auf die Best\u{e4}tigung"), "the profile says what is pending");
    // A change can be given up (a typo): nothing is pending then. Put back for what follows.
    let pending: (String, String) = sqlx::query_as("SELECT pending_email, verify_hash FROM users WHERE email = 'jo@x.de'").fetch_one(&app.db).await.unwrap();
    assert_eq!(buddy.post("/profile/email/keep", "").await, "/profile");
    assert!(!buddy.page("/profile").await.contains("wartet auf die Best\u{e4}tigung"));
    assert_eq!(sqlx::query_scalar::<_, String>("SELECT pending_email || verify_hash FROM users WHERE email = 'jo@x.de'").fetch_one(&app.db).await.unwrap(), "");
    sqlx::query("UPDATE users SET pending_email = ?, verify_hash = ? WHERE email = 'jo@x.de'").bind(&pending.0).bind(&pending.1).execute(&app.db).await.unwrap();
    let to_victim: i64 = sqlx::query_scalar("SELECT count(*) FROM emails WHERE to_addr = 'victim@x.de'").fetch_one(&app.db).await.unwrap();
    assert_eq!(to_victim, 0);
    let mail: String = sqlx::query_scalar("SELECT body FROM emails WHERE to_addr = 'jo2@x.de'").fetch_one(&app.db).await.unwrap();
    let link = mail.split("http://test").nth(1).unwrap().split_whitespace().next().unwrap().to_owned();
    assert!(buddy.page("/profile").await.contains("placeholder=\"jo@x.de\""), "unchanged until confirmed");
    let notice: String = sqlx::query_scalar("SELECT body FROM emails WHERE to_addr = 'jo@x.de' ORDER BY id DESC").fetch_one(&app.db).await.unwrap();
    assert!(notice.contains("jo2@x.de"), "the old address is told: {notice}");
    buddy.send("GET", &link, "", None).await;
    assert!(buddy.page("/profile").await.contains("placeholder=\"jo2@x.de\""));
    admin.post("/admin/settings", "mail_from=").await;
    buddy.post("/profile/email", "email=jo3%40x.de&current=supersecret1").await;
    assert!(buddy.page("/profile").await.contains("placeholder=\"jo3@x.de\""), "without mail delivery it changes at once");
    // The team writes first: a ticket in the client's name, answered, with a mail to the client.
    let mails: i64 = sqlx::query_scalar("SELECT count(*) FROM emails WHERE to_addr = 'kim@x.de'").fetch_one(&app.db).await.unwrap();
    assert_eq!(client.send("POST", "/admin/clients/2/ticket", "subject=x&body=y", Some("http://test")).await.status, StatusCode::FORBIDDEN);
    assert_eq!(admin.send("POST", "/admin/clients/2/ticket", "subject=&body=y", Some("http://test")).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(admin.send("POST", "/admin/clients/1/ticket", "subject=x&body=y", Some("http://test")).await.status, StatusCode::NOT_FOUND, "not for the team itself");
    let written = admin.post("/admin/clients/2/ticket", "subject=Wartung+am+Samstag&body=Ihr+Server+zieht+um.").await;
    let seen = client.page(&written).await;
    assert!(seen.contains("Wartung am Samstag") && seen.contains("Ihr Server zieht um."), "{seen}");
    assert!(admin.page("/admin/tickets?status=answered").await.contains("Wartung am Samstag"));
    assert_eq!(mails + 1, sqlx::query_scalar::<_, i64>("SELECT count(*) FROM emails WHERE to_addr = 'kim@x.de'").fetch_one(&app.db).await.unwrap());
    tourist.send("POST", "/lang/xx", "", Some("http://test")).await;
    assert!(tourist.page("/").await.contains("Log in"), "unknown languages fall back");

    // Plan change through the page: a cheaper plan of the same kind applies at once.
    admin.post("/admin/products", "name=Web+XS&description=1+GB&price=5&cycle=monthly&module=manual&config=").await;
    // A product with nothing in stock is shown as sold out; the form wants a number.
    let rare = "name=Rare&description=&price=5&cycle=monthly&module=manual&config=&active=1&stock=";
    assert_eq!(admin.send("POST", "/admin/products", &format!("{rare}few"), Some("http://test")).await.status, StatusCode::BAD_REQUEST);
    admin.post("/admin/products", &format!("{rare}0")).await;
    assert!(tourist.page("/").await.contains("Sold out"));
    let rare_id: i64 = sqlx::query_scalar("SELECT max(id) FROM products").fetch_one(&app.db).await.unwrap();
    assert!(admin.page(&format!("/admin/products/{rare_id}")).await.contains("name=\"stock\" value=\"0\""));
    admin.post(&format!("/admin/products/{rare_id}"), "name=Rare&description=&price=5&cycle=monthly&module=manual&config=").await;
    // A hidden product is not in the shop, but its order page works for whoever has the link.
    admin.post("/admin/products", "name=Sonderdeal&description=&price=3&cycle=monthly&module=manual&config=&hidden=1").await;
    let deal: i64 = sqlx::query_scalar("SELECT max(id) FROM products").fetch_one(&app.db).await.unwrap();
    assert!(!tourist.page("/").await.contains("Sonderdeal") && client.page(&format!("/order/{deal}")).await.contains("Sonderdeal"));
    assert!(admin.page(&format!("/admin/products/{deal}")).await.contains(&format!("href=\"/order/{deal}\"")));
    assert!(!client.page("/services/1").await.contains("Sonderdeal"), "not offered as a plan to change to either");
    let shown = "name=Sonderdeal&description=&price=3&cycle=monthly&module=manual&config=";
    admin.post(&format!("/admin/products/{deal}"), &format!("{shown}&active=1")).await;
    assert!(client.page("/services/1").await.contains("Sonderdeal"), "listed again, it is");
    admin.post(&format!("/admin/products/{deal}"), shown).await; // switched off for the rest of the journey
    let xs: i64 = sqlx::query_scalar("SELECT id FROM products WHERE name = 'Web XS'").fetch_one(&app.db).await.unwrap();
    let service = client.page("/services/1").await;
    assert!(service.contains("Web XS (5,00"), "{service}");
    assert_eq!(stranger.send("POST", "/services/1/plan", &format!("product_id={xs}"), None).await.status, StatusCode::NOT_FOUND);
    assert_eq!(client.send("POST", "/services/1/plan", "product_id=999", None).await.status, StatusCode::BAD_REQUEST);
    let paid_plan: i64 = sqlx::query_scalar("SELECT product_id FROM services WHERE id = 1").fetch_one(&app.db).await.unwrap();
    assert_eq!(client.post("/services/1/plan", &format!("product_id={xs}")).await, "/services/1");
    // Back to the plan this term was paid at costs nothing: it is not billed a second time.
    assert_eq!(client.post("/services/1/plan", &format!("product_id={paid_plan}")).await, "/services/1");
    assert_eq!(client.post("/services/1/plan", &format!("product_id={xs}")).await, "/services/1");
    assert!(client.page("/services/1").await.contains("<h1>Web XS"));

    // Reverse charge: the admin switches it on for a checked VAT ID; a changed VAT ID switches it off.
    admin.post("/admin/clients/2", "name=Kim&email=kim%40x.de&company=Kim+GmbH&address=Wien&vat_id=ATU12345678&reverse_charge=1").await;
    let net = admin.post("/admin/clients/2/invoice", "description=Beratung&amount=119").await;
    let page = client.page(&net).await;
    assert!(page.contains("Steuerschuldnerschaft des Leistungsempfängers") && page.contains("USt-IdNr.: ATU12345678"), "{page}");
    assert!(page.contains("100,00 €") && !page.contains("119,00 €") && !page.contains("Umsatzsteuer 19"));
    // A name is one line: a line break in it would start a line of its own in mails and documents.
    assert_eq!(client.send("POST", "/profile", "name=Kim%0A%23+Rechnung&company=&address=", None).await.status, StatusCode::BAD_REQUEST);
    // A corrected address still reaches the open invoice: only a change of the VAT ID or the country freezes it.
    client.post("/profile", "name=Kim&company=Kim+GmbH&address=Linz&vat_id=ATU12345678").await;
    assert!(client.page(&net).await.contains("Linz"));
    client.post("/profile", "name=Kim&company=Kim+GmbH&address=Wien&vat_id=ATU12345678").await;
    client.post("/profile", "name=Kim&company=Kim+GmbH&address=Wien&vat_id=ATU99999999").await;
    let on: bool = sqlx::query_scalar("SELECT reverse_charge FROM users WHERE id = 2").fetch_one(&app.db).await.unwrap();
    assert!(!on);
    // The open invoice written without VAT keeps the number it rests on.
    assert!(client.page(&net).await.contains("USt-IdNr.: ATU12345678"));
    // So does another country: the team checked the number for a client abroad, not for one at home.
    for (country, stays) in [("AT", true), ("DE", false)] {
        sqlx::query("UPDATE users SET reverse_charge = 1, country = 'AT' WHERE id = 2").execute(&app.db).await.unwrap();
        client.post("/profile", &format!("name=Kim&company=Kim+GmbH&address=Wien&vat_id=ATU99999999&country={country}")).await;
        let on: bool = sqlx::query_scalar("SELECT reverse_charge FROM users WHERE id = 2").fetch_one(&app.db).await.unwrap();
        assert_eq!(on, stays, "{country}");
    }
    // What is printed on invoices has a size: no endless company name, no address of twenty lines.
    assert_eq!(admin.send("POST", "/admin/clients/2", &format!("name=Kim&email=kim%40x.de&company=Kim+GmbH&address=Wien&vat_id={}", "1".repeat(31)), None).await.status, StatusCode::BAD_REQUEST, "the admin's form has the same limits");
    for long in [format!("company={}&address=Wien", "K".repeat(201)), format!("company=K&address={}", "Weg+1%0D%0A".repeat(9)), "company=K%0AGmbH&address=Wien".to_owned(), format!("company=K&address=Wien&vat_id={}", "1".repeat(31))] {
        assert_eq!(client.send("POST", "/profile", &format!("name=Kim&{long}"), None).await.status, StatusCode::BAD_REQUEST, "{long}");
    }

    // Credit: the admin books it, the client pays an invoice with it; too little is refused.
    let bill = admin.post("/admin/clients/2/invoice", "description=Extra&amount=30").await;
    let owed: i64 = sqlx::query_scalar("SELECT sum(total_cents) FROM invoices WHERE user_id = 2 AND status = 'unpaid'").fetch_one(&app.db).await.unwrap();
    assert!(owed >= 3000 && client.page("/dashboard").await.contains(&format!("Offen insgesamt: {},{:02}", owed / 100, owed % 100)), "{owed}");
    admin.post("/admin/clients/2/credit", "amount=29,99&note=%C3%9Cberweisung").await;
    assert_eq!(client.send("POST", &format!("{bill}/credit"), "", None).await.status, StatusCode::BAD_REQUEST);
    assert!(!client.page(&bill).await.contains("Mit Guthaben bezahlen"));
    admin.post("/admin/clients/2/credit", "amount=10&note=bar").await;
    assert!(client.page("/dashboard").await.contains("Guthaben: 39,99 €"));
    assert!(client.page(&bill).await.contains("Mit Guthaben bezahlen"));
    assert_eq!(stranger.send("POST", &format!("{bill}/credit"), "", None).await.status, StatusCode::NOT_FOUND);
    client.post(&format!("{bill}/credit"), "").await;
    // The client sees the bookings behind the balance, their own only.
    let seen = client.page("/dashboard").await;
    assert!(seen.contains("<details>") && seen.contains("Überweisung") && seen.contains("<td>bar</td>"), "{seen}");
    assert!(!stranger.page("/dashboard").await.contains("<details>"));
    assert!(client.page(&bill).await.contains("bezahlt") && admin.page("/admin/clients/2").await.contains("Guthaben: 9,99 €"));
    // The webhook heard of each booking: two by the admin, one that paid the invoice.
    let booked: Vec<i64> = sqlx::query_scalar("SELECT json_extract(data, '$.amount_cents') FROM events WHERE event = 'credit.booked' AND json_extract(data, '$.client_id') = 2 ORDER BY id").fetch_all(&app.db).await.unwrap();
    assert_eq!(booked[booked.len() - 3..], [2999, 1000, -3000], "what is left is the 9,99 shown above");
    assert_eq!(admin.send("POST", "/admin/clients/2/credit", "amount=10&note=x&take=1", None).await.status, StatusCode::BAD_REQUEST);

    // Notes of the team stay on the admin's page.
    admin.post("/admin/clients/2", "name=Kim&email=kim%40x.de&company=Kim+GmbH&address=Wien&notes=ruft+gern+an").await;
    assert!(admin.page("/admin/clients/2").await.contains("ruft gern an"));
    // The team sees whether the address was ever confirmed: mails to an unconfirmed one may go nowhere.
    let confirmed: bool = sqlx::query_scalar("SELECT email_verified FROM users WHERE id = 2").fetch_one(&app.db).await.unwrap();
    sqlx::query("UPDATE users SET email_verified = 0 WHERE id = 2").execute(&app.db).await.unwrap();
    assert!(admin.page("/admin/clients/2").await.contains("noch nicht best\u{e4}tigt"));
    sqlx::query("UPDATE users SET email_verified = 1 WHERE id = 2").execute(&app.db).await.unwrap();
    assert!(!admin.page("/admin/clients/2").await.contains("noch nicht best\u{e4}tigt"));
    sqlx::query("UPDATE users SET email_verified = ? WHERE id = 2").bind(confirmed).execute(&app.db).await.unwrap();
    assert!(!client.page("/profile").await.contains("ruft gern an") && !client.page("/dashboard").await.contains("ruft gern an"));

    // The client list can be searched.
    let found = admin.page("/admin/clients?q=KIM").await;
    assert!(found.contains("/admin/clients/2") && !found.contains("/admin/clients/1\""), "{found}");
    // Capital umlauts are no obstacle, in the lists either: "özdemir" finds "Özdemir".
    let company: String = sqlx::query_scalar("SELECT company FROM users WHERE id = 2").fetch_one(&app.db).await.unwrap();
    sqlx::query("UPDATE users SET company = 'Özdemir & Über GmbH' WHERE id = 2").execute(&app.db).await.unwrap();
    assert!(admin.page("/admin/clients?q=%C3%B6zdemir").await.contains("/admin/clients/2"));
    assert!(admin.page("/admin/invoices?q=%C3%9CBER+gmbh").await.contains("href=\"/invoices/"));
    assert!(!admin.page("/admin/invoices?q=%C3%A4zdemir").await.contains("href=\"/invoices/"));
    sqlx::query("UPDATE users SET company = ? WHERE id = 2").bind(company).execute(&app.db).await.unwrap();

    // SEPA direct debit: off until set up; then a mandate, a collection file, and the money arriving.
    assert_eq!(client.send("POST", "/profile/sepa", "holder=Kim&iban=DE89370400440532013000&accept=1", None).await.status, StatusCode::NOT_FOUND);
    admin.post("/admin/settings", "sepa_creditor_id=DE98ZZZ09999999999&sepa_iban=DE02120300000000202051").await;
    assert_eq!(client.send("POST", "/profile/sepa", "holder=Kim&iban=DE89370400440532013001&accept=1", None).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(client.send("POST", "/profile/sepa", "holder=Kim&iban=DE89370400440532013000", None).await.status, StatusCode::BAD_REQUEST);
    // Without a mandate, an open invoice tells its client that direct debit exists (and nobody else).
    let open: i64 = sqlx::query_scalar("SELECT id FROM invoices WHERE user_id = 2 AND status = 'unpaid' AND total_cents > 0").fetch_one(&app.db).await.unwrap();
    assert!(client.page(&format!("/invoices/{open}")).await.contains("href=\"/profile\">Mandat im Profil erteilen"));
    assert!(!admin.page(&format!("/invoices/{open}")).await.contains("Mandat im Profil erteilen"));
    let long = format!("holder={}&iban=DE89370400440532013000&accept=1", "K".repeat(71));
    assert_eq!(client.send("POST", "/profile/sepa", &long, None).await.status, StatusCode::BAD_REQUEST, "no room for that in a bank file");
    client.post("/profile/sepa", "holder=Kim+M%C3%BCller&iban=de89+3704+0044+0532+0130+00&accept=1").await;
    assert!(!client.page(&format!("/invoices/{open}")).await.contains("Mandat im Profil erteilen"), "with a mandate the invoice is collected");
    assert!(client.page("/profile").await.contains("DE89 … 3000"));
    let debit = admin.post("/admin/clients/2/invoice", "description=Wartung&amount=20").await;
    let other = admin.post("/admin/clients/2/invoice", "description=Extra&amount=5").await;
    let mail: String = sqlx::query_scalar("SELECT body FROM emails ORDER BY id DESC").fetch_one(&app.db).await.unwrap();
    assert!(mail.contains("per SEPA-Lastschrift") && mail.contains("DE98ZZZ09999999999"), "{mail}");
    let page = client.page(&debit).await;
    assert!(page.contains("per SEPA-Lastschrift vom Konto DE89 … 3000") && !page.contains("Bezahlen per") && !page.contains("Mit Guthaben bezahlen"));
    // Not for the renewal of a term the client cancelled: the debit file leaves it out, so it is theirs to pay or not.
    let debit_id = debit.trim_start_matches("/invoices/");
    let before: (Option<i64>, Option<String>) = sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT service_id, period FROM invoice_items WHERE invoice_id = {debit_id}"))).fetch_one(&app.db).await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("UPDATE invoice_items SET service_id = 1, period = (SELECT next_due FROM services WHERE id = 1) WHERE invoice_id = {debit_id}"))).execute(&app.db).await.unwrap();
    sqlx::query("UPDATE services SET cancel_at_period_end = 1 WHERE id = 1 AND next_due IS NOT NULL").execute(&app.db).await.unwrap();
    assert!(!client.page(&debit).await.contains("per SEPA-Lastschrift vom Konto"));
    sqlx::query("UPDATE services SET cancel_at_period_end = 0 WHERE id = 1").execute(&app.db).await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("UPDATE invoice_items SET service_id = ?, period = ? WHERE invoice_id = {debit_id}"))).bind(before.0).bind(before.1).execute(&app.db).await.unwrap();
    // "SEPA-Lastschrift": the PDF says it too, so nobody transfers what is collected anyway.
    assert!(client.page(&format!("{debit}/pdf")).await.contains("534550412D4C617374736368726966"));
    assert!(admin.page("/admin/sepa").await.contains("Wartet auf Einzug"));
    assert!(admin.page("/admin").await.contains("</strong>Lastschriften einzuziehen</a>"));
    assert_eq!(admin.send("POST", "/admin/sepa", "collect_on=2020-01-01", None).await.status, StatusCode::BAD_REQUEST);
    let first_due: String = sqlx::query_scalar("SELECT min(due_date) FROM invoices WHERE user_id = 2 AND status = 'unpaid' AND total_cents > 0 AND sepa_file_id IS NULL").fetch_one(&app.db).await.unwrap();
    assert!(admin.page("/admin/sepa").await.contains(&format!("name=\"collect_on\" value=\"{first_due}\"")), "the form suggests a day that takes something: {first_due}");
    assert_eq!(client.send("POST", "/admin/sepa", "collect_on=2999-01-01", None).await.status, StatusCode::FORBIDDEN);
    // Clients were told "on the due date at the earliest": a file for tomorrow takes nothing yet.
    let tomorrow: String = sqlx::query_scalar("SELECT date('now', 'localtime', '+1 day')").fetch_one(&app.db).await.unwrap();
    let early = admin.send("POST", "/admin/sepa", &format!("collect_on={tomorrow}"), None).await;
    assert!(early.status == StatusCode::BAD_REQUEST && early.body.contains("bis zu diesem Tag f\u{e4}llig"), "{}", early.body);
    admin.post("/admin/sepa", "collect_on=2999-01-01").await;
    let xml = admin.page("/admin/sepa/1.xml").await;
    assert!(xml.contains("<ReqdColltnDt>2999-01-01</ReqdColltnDt>") && xml.contains("<Nm>Kim Mueller</Nm>") && xml.contains("<InstdAmt Ccy=\"EUR\">"), "{xml}");
    assert_eq!(client.send("GET", "/admin/sepa/1.xml", "", None).await.status, StatusCode::FORBIDDEN);
    assert_eq!(admin.send("POST", "/admin/sepa", "collect_on=2999-01-01", None).await.status, StatusCode::BAD_REQUEST, "nothing left to collect");
    assert!(!admin.page("/admin").await.contains("Lastschriften einzuziehen"));
    // One invoice of the file is paid by bank transfer before the debit arrives: the team hears of the second payment.
    crate::billing::mark_paid(&app, other.rsplit('/').next().unwrap().parse().unwrap(), "bank", None).await.unwrap();
    for _ in 0..2 {
        admin.post("/admin/sepa/1/paid", "").await;
    }
    let told: i64 = sqlx::query_scalar("SELECT count(*) FROM activity WHERE text LIKE '%SEPA%#1%' AND (text LIKE '%twice%' OR text LIKE '%doppelt%')").fetch_one(&app.db).await.unwrap();
    assert_eq!(told, 1);
    assert!(client.page(&debit).await.contains("bezahlt"));
    // Confirmed: done. Until then the confirmation stays on offer also with nothing left open
    // (all of it paid another way or cancelled): only it reports what the bank collected twice.
    assert!(!admin.page("/admin/sepa").await.contains("action=\"/admin/sepa/1/paid\""));
    sqlx::query("UPDATE sepa_files SET confirmed_at = NULL").execute(&app.db).await.unwrap();
    assert!(admin.page("/admin/sepa").await.contains("action=\"/admin/sepa/1/paid\"><button class=\"quiet\">Geld eingegangen</button>"));
    admin.post("/admin/sepa/1/paid", "").await;
    client.post("/profile/sepa/revoke", "").await;
    assert!(!client.page("/profile").await.contains("DE89 … 3000"));

    // A service message goes to every client with a running service, not to the others.
    sqlx::query("INSERT INTO events (event, data, tries) VALUES ('ticket.created', '{\"ticket_id\":1}', 3)").execute(&app.db).await.unwrap();
    let events = admin.page("/admin/events").await;
    assert!(events.contains("Kein Event-Webhook eingetragen") && !events.contains("/admin/events/test"), "no webhook, so no test button");
    assert!(events.contains("Webhook-Ereignisse") && events.contains("ticket.created") && events.contains("Versuche: 3"), "{events}");
    let note = "<p class=\"note\"><a href=\"/admin/events\">";
    assert!(admin.page("/admin").await.contains(note), "the overview points to an event that failed");
    sqlx::query("UPDATE events SET tries = 12 WHERE tries = 3").execute(&app.db).await.unwrap();
    assert!(admin.page("/admin").await.contains(note), "also to one that was given up");
    assert!(admin.page("/admin/events").await.contains("aufgegeben nach 12 Versuchen"));
    sqlx::query("UPDATE events SET tries = 3 WHERE tries = 12").execute(&app.db).await.unwrap();
    assert_eq!(client.status("POST", "/admin/events").await, StatusCode::FORBIDDEN);
    assert_eq!(client.status("POST", "/admin/events/test").await, StatusCode::FORBIDDEN);
    admin.post("/admin/events/test", "").await;
    assert!(admin.page("/admin/events").await.contains("test.ping"));
    sqlx::query("DELETE FROM events WHERE event = 'test.ping'").execute(&app.db).await.unwrap();
    assert!(events.contains("action=\"/admin/events\""), "something waits, so it can be sent again");
    sqlx::query("UPDATE events SET next_try = '2099-01-01' WHERE tries = 3").execute(&app.db).await.unwrap();
    admin.post("/admin/events", "").await;
    let due: i64 = sqlx::query_scalar("SELECT count(*) FROM events WHERE tries = 0 AND next_try <= datetime('now') AND data = '{\"ticket_id\":1}'").fetch_one(&app.db).await.unwrap();
    assert_eq!(due, 1);
    sqlx::query("DELETE FROM events WHERE data = '{\"ticket_id\":1}' AND event = 'ticket.created' AND sent_at IS NULL").execute(&app.db).await.unwrap();
    admin.post("/admin/emails", "subject=Wartung+am+Sonntag&body=Kurz+offline.").await;
    let to: Vec<String> = sqlx::query_scalar("SELECT to_addr FROM emails WHERE subject = 'Wartung am Sonntag' ORDER BY to_addr").fetch_all(&app.db).await.unwrap();
    assert_eq!(to, ["kim@x.de"]);
    assert_eq!(client.send("POST", "/admin/emails", "subject=a&body=b", None).await.status, StatusCode::FORBIDDEN);
    // A mail that was given up on gets its attempts back; one that was sent is left alone.
    sqlx::query("UPDATE emails SET attempts = 5 WHERE subject = 'Wartung am Sonntag'").execute(&app.db).await.unwrap();
    sqlx::query("UPDATE emails SET attempts = 5, sent_at = datetime('now') WHERE id = 1").execute(&app.db).await.unwrap();
    assert!(admin.page("/admin").await.contains("nicht mehr versucht werden: 1."), "the overview warns");
    // The mail search finds umlauts, whatever their case.
    sqlx::query("INSERT INTO emails (to_addr, subject, body, sent_at) VALUES ('x@x.de', 'Änderung der Überweisung', '', datetime('now'))").execute(&app.db).await.unwrap();
    for q in ["%C3%A4nderung", "%C3%9CBERWEISUNG"] {
        assert!(admin.page(&format!("/admin/emails?q={q}")).await.contains("Änderung der Überweisung"), "{q}");
    }
    sqlx::query("DELETE FROM emails WHERE to_addr = 'x@x.de'").execute(&app.db).await.unwrap();
    // The mail list can be searched by recipient or subject, whatever the case.
    let found = admin.page("/admin/emails?q=WARTUNG").await;
    assert!(found.contains("Wartung am Sonntag") && !found.contains("RE-00001"), "{found}");
    assert!(admin.page("/admin/emails?q=KIM%40x.de").await.contains("RE-00001"));
    assert!(admin.page("/admin/clients/2").await.contains("href=\"/admin/emails?q=kim%40x.de\""), "the client's page leads there");
    assert_eq!(client.send("POST", "/admin/emails/retry", "", None).await.status, StatusCode::FORBIDDEN);
    assert_eq!(admin.post("/admin/emails/retry", "").await, "/admin/emails");
    let attempts: Vec<i64> = sqlx::query_scalar("SELECT attempts FROM emails WHERE subject = 'Wartung am Sonntag' OR id = 1 ORDER BY id").fetch_all(&app.db).await.unwrap();
    assert_eq!(attempts, [5, 0]);

    // Product options: the admin adds one, the client ticks it, and it is on the invoice and in the price.
    admin.post("/admin/products/1/options", "name=Backup&price=2").await;
    assert!(admin.page("/admin/products/1").await.contains("Backup"));
    assert!(client.page("/order/1").await.contains("name=\"option_1\""));
    let (plain, ticked) = (client.page("/order/1").await, client.page("/order/1?option_1=1").await);
    let due = |page: &str| page.split("Heute fällig").nth(1).unwrap().split("</tr>").next().unwrap().to_string();
    assert!(ticked.contains("value=\"1\" checked") && due(&plain) != due(&ticked), "the total follows the ticked options: {}", due(&ticked));
    let with_option = client.post("/order/1", "accept=1&option_1=1").await;
    let page = client.page(&with_option).await;
    assert!(page.contains("+ Backup"), "{page}");
    let booked: i64 = sqlx::query_scalar("SELECT max(id) FROM services").fetch_one(&app.db).await.unwrap();
    assert!(client.page(&format!("/services/{booked}")).await.contains("<td>Backup</td>"));
    assert_eq!(client.send("POST", "/order/1", "accept=1&option_99=1", None).await.status, StatusCode::BAD_REQUEST);
    admin.post("/admin/products/1/options/1/toggle", "").await;
    assert!(!client.page("/order/1").await.contains("option_1"));

    // The public cancellation form (German law): works without login, confirms by mail, lands with the team.
    let mut visitor = Browser::new(&app);
    assert!(visitor.page("/").await.contains("Verträge hier kündigen"));
    assert!(visitor.page("/cancel").await.contains("Jetzt kündigen"));
    assert_eq!(visitor.send("POST", "/cancel", "name=Kim&email=nope&contract=Web", None).await.status, StatusCode::BAD_REQUEST);
    // An address with a blank in it or of absurd length is no address, at sign-up or when the team edits a client.
    for email in ["a+b%40x.de".to_owned(), format!("{}%40x.de", "a".repeat(250))] {
        assert!(visitor.send("POST", "/register", &format!("name=Bot&email={email}&password=supersecret1"), None).await.body.contains("g\u{fc}ltige E-Mail angeben"), "{email}");
        assert_eq!(admin.send("POST", "/admin/clients/2", &format!("name=Kim&email={email}&company=&address="), None).await.status, StatusCode::BAD_REQUEST, "{email}");
    }
    let odd: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE email LIKE '% %' OR length(email) > 254").fetch_one(&app.db).await.unwrap();
    assert_eq!(odd, 0);
    assert_eq!(visitor.page("/health").await, "ok");
    // Programs that fill in the hidden field get nowhere, here and when registering.
    assert_eq!(visitor.send("POST", "/cancel", "name=Bot&email=bot%40x.de&contract=Web&hp_note=x", None).await.status, StatusCode::BAD_REQUEST);
    assert!(visitor.send("POST", "/register", "name=Bot&email=bot%40x.de&password=supersecret1&hp_note=x", None).await.body.contains("versteckte Feld"));
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM users WHERE email = 'bot@x.de'").fetch_one(&app.db).await.unwrap(), 0);
    let done = visitor.send("POST", "/cancel", "name=Kim+M&email=kim%40x.de&contract=Web+S+example.org&extraordinary=0&reason=&wanted=2027-03-31", None).await;
    assert!(done.status == StatusCode::OK && done.body.contains("Ihre Kündigung ist eingegangen") && done.body.contains("31.03.2027"), "{}", done.body);
    let mail: (String, String) = sqlx::query_as("SELECT subject, body FROM emails WHERE to_addr = 'kim@x.de' ORDER BY id DESC").fetch_one(&app.db).await.unwrap();
    assert!(mail.0.contains("Eingangsbestätigung") && mail.1.contains("Web S example.org") && mail.1.contains("31.03.2027"), "{mail:?}");
    // Writing the address in capitals is not a way around the limit.
    for spelling in ["kim", "KIM", "Kim", "kim"] {
        visitor.send("POST", "/cancel", &format!("name=Kim+M&email={spelling}%40x.de&contract=Nochmal"), None).await;
    }
    let (mails, recorded): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM emails WHERE lower(to_addr) = 'kim@x.de' AND subject LIKE 'Eingangsbest%'), (SELECT count(*) FROM cancellations)",
    )
    .fetch_one(&app.db).await.unwrap();
    assert_eq!((mails, recorded), (3, 5), "nobody can be buried in confirmations, but every cancellation is recorded");
    // A withdrawal goes through the same form, worded as one, and is confirmed as one.
    assert!(visitor.page("/withdraw").await.contains("Widerruf bestätigen"));
    let withdrawn = visitor.send("POST", "/cancel", "name=Ole&email=ole%40x.de&contract=Web+S&withdrawal=1&extraordinary=1", None).await;
    assert!(withdrawn.status == StatusCode::OK && withdrawn.body.contains("Ich widerrufe diesen Vertrag."), "{}", withdrawn.body);
    let mailed: i64 = sqlx::query_scalar("SELECT count(*) FROM emails WHERE to_addr = 'ole@x.de' AND subject = 'Eingangsbestätigung Ihres Widerrufs' AND body LIKE '%Ich widerrufe%'")
        .fetch_one(&app.db)
        .await
        .unwrap();
    assert_eq!(mailed, 1);
    assert!(admin.page("/admin/cancellations").await.contains("<strong>Widerruf</strong>"));
    let list = admin.page("/admin/cancellations").await;
    assert!(list.contains("Web S example.org") && list.contains("/admin/clients/2"), "{list}");
    admin.post("/admin/cancellations/1/done", "on=1").await;
    assert!(admin.page("/admin/cancellations").await.contains("Wieder öffnen"));
    assert_eq!(client.send("GET", "/admin/cancellations", "", None).await.status, StatusCode::FORBIDDEN);

    // The admin's promise to wait on a service: a date or nothing, and the page shows it.
    assert_eq!(admin.send("POST", "/admin/services/1/grace", "until=soon", Some("http://test")).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(client.send("POST", "/admin/services/1/grace", "until=2027-01-31", Some("http://test")).await.status, StatusCode::FORBIDDEN);
    admin.post("/admin/services/1/grace", "until=2027-01-31").await;
    assert!(admin.page("/services/1").await.contains("name=\"until\" value=\"2027-01-31\""));
    assert!(!client.page("/services/1").await.contains("name=\"until\""));
    admin.post("/admin/services/1/grace", "until=").await;
    // Support staff: tickets and looking clients up, nothing else of the administration.
    let jo: i64 = sqlx::query_scalar("SELECT id FROM users WHERE email = 'jo3@x.de'").fetch_one(&app.db).await.unwrap();
    assert_eq!(buddy.status("GET", "/admin/tickets").await, StatusCode::FORBIDDEN);
    assert_eq!(buddy.status("GET", "/tickets/1").await, StatusCode::NOT_FOUND);
    admin.post(&format!("/admin/clients/{jo}"), "name=Jo&email=jo3%40x.de&company=&address=&is_support=1").await;
    assert!(buddy.page("/dashboard").await.contains("/admin/tickets") && !buddy.page("/dashboard").await.contains("/admin/settings"));
    assert!(buddy.page("/admin/tickets").await.contains("/tickets/1") && buddy.page("/admin/clients").await.contains("/admin/clients/2"));
    let looked_up = buddy.page("/admin/clients/2").await;
    assert!(looked_up.contains("kim@x.de") && looked_up.contains("ruft gern an") && looked_up.matches("<form class=\"stack\"").count() == 1, "{looked_up}");
    assert!(looked_up.contains("action=\"/admin/clients/2/ticket\""), "writing to the client is the one form support staff get");
    assert!(!looked_up.contains("href=\"/services/") && !looked_up.contains("href=\"/invoices/"));
    // The team sees when a client last logged in.
    assert!(admin.page("/admin/clients/2").await.contains("War zuletzt am"));
    let quiet = sqlx::query("INSERT INTO users (email, name, password_hash) VALUES ('quiet@x.de', 'Quiet', 'x')").execute(&app.db).await.unwrap().last_insert_rowid();
    assert!(admin.page(&format!("/admin/clients/{quiet}")).await.contains("noch nie angemeldet"));
    // A file on a ticket: stored with a tamed name, downloadable by both sides and nobody else,
    // and only ever as a download.
    let upload = |name: &str, content: &str| format!("--X\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: text/html\r\n\r\n{content}\r\n--X--\r\n");
    let sent = client.send("POST", "/tickets/1/file", &upload("../Bild schirm<1>.html", "<script>alert(1)</script>"), None).await;
    assert_eq!((sent.status, sent.location.as_str()), (StatusCode::SEE_OTHER, "/tickets/1"), "{}", sent.body);
    let (file_id, name): (i64, String) = sqlx::query_as("SELECT id, file_name FROM ticket_messages WHERE file IS NOT NULL").fetch_one(&app.db).await.unwrap();
    assert_eq!(name, "Bild_schirm_1_.html");
    assert!(buddy.page("/tickets/1").await.contains(&format!("/tickets/1/files/{file_id}\">Bild_schirm_1_.html</a> (1 kB)")));
    let got = buddy.send("GET", &format!("/tickets/1/files/{file_id}"), "", None).await;
    assert_eq!((got.status, got.body.as_str()), (StatusCode::OK, "<script>alert(1)</script>"));
    assert_eq!(stranger.status("GET", &format!("/tickets/1/files/{file_id}")).await, StatusCode::NOT_FOUND);
    assert_eq!(client.send("POST", "/tickets/1/file", &upload("", ""), None).await.status, StatusCode::BAD_REQUEST);
    let big = "x".repeat(6 * 1024 * 1024);
    assert_eq!(client.send("POST", "/tickets/1/file", &upload("big.log", &big), None).await.status, StatusCode::BAD_REQUEST);

    // Reply templates: the team inserts one into what is typed so far; nothing is sent by that.
    admin.post("/admin/settings", "reply_templates=DNS%0D%0ADie+Nameserver+lauten+ns1.x.de%0D%0A---%0D%0AGru%C3%9F%0D%0AViele+Gr%C3%BC%C3%9Fe%0D%0A%0D%0ADas+Team").await;
    let messages: i64 = sqlx::query_scalar("SELECT count(*) FROM ticket_messages").fetch_one(&app.db).await.unwrap();
    let drafted = buddy.send("POST", "/tickets/1", "body=Hallo+Kim&template=1&insert=1", None).await;
    assert!(!drafted.body.contains("name=\"internal\" value=\"1\" checked"));
    assert!(buddy.send("POST", "/tickets/1", "body=x&template=1&insert=1&internal=1", None).await.body.contains("name=\"internal\" value=\"1\" checked"), "the tick survives inserting a template");
    assert!(drafted.status == StatusCode::OK && drafted.body.contains("Hallo Kim\n\nViele Grüße\n\nDas Team</textarea>"), "{}", drafted.body);
    assert_eq!(messages, sqlx::query_scalar::<_, i64>("SELECT count(*) FROM ticket_messages").fetch_one(&app.db).await.unwrap());
    assert!(!client.page("/tickets/1").await.contains("Antwortbaustein"), "clients get no templates");
    assert!(!client.send("POST", "/tickets/1", "body=x&template=0&insert=1", None).await.body.contains("Nameserver"));
    buddy.post("/tickets/1", "body=Support+hier").await;
    assert!(client.page("/tickets/1").await.contains("Support hier"));
    for path in ["/admin", "/admin/settings", "/admin/invoices", "/admin/services", "/admin/api", "/admin/log", "/admin/emails", "/admin/sepa", "/admin/cancellations"] {
        assert_eq!(buddy.status("GET", path).await, StatusCode::FORBIDDEN, "{path}");
    }
    assert_eq!(buddy.send("POST", "/admin/clients/2", "name=X&email=x%40x.de&company=&address=", None).await.status, StatusCode::FORBIDDEN);
    assert_eq!(buddy.send("POST", "/admin/clients/2/credit", "amount=5&note=x", None).await.status, StatusCode::FORBIDDEN);
    assert_eq!(buddy.status("GET", "/services/1").await, StatusCode::NOT_FOUND);
    assert_eq!(buddy.status("GET", "/invoices/1").await, StatusCode::NOT_FOUND);
    admin.post(&format!("/admin/clients/{jo}"), "name=Jo&email=jo3%40x.de&company=&address=").await;
    assert_eq!(buddy.status("GET", "/admin/tickets").await, StatusCode::FORBIDDEN, "the role can be taken away again");

    // Closing an account: not while something runs; afterwards the personal data is gone, the invoices stay.
    assert!(client.send("POST", "/profile/close", "current=nope", None).await.body.contains("stimmt nicht"));
    let (kim_email, kim_password): (String, String) = sqlx::query_as("SELECT email, password_hash FROM users WHERE id = 2").fetch_one(&app.db).await.unwrap();
    assert_eq!(admin.send("POST", "/admin/clients/2/close", "", None).await.status, StatusCode::BAD_REQUEST, "services are still running");
    assert_eq!(admin.send("POST", "/admin/clients/1/close", "", None).await.status, StatusCode::BAD_REQUEST, "never the team");
    let mut leaver = Browser::new(&app);
    leaver.post("/register", "name=Lea+Weg&email=lea%40x.de&password=supersecret1").await;
    let lea: i64 = sqlx::query_scalar("SELECT id FROM users WHERE email = 'lea@x.de'").fetch_one(&app.db).await.unwrap();
    let bill = crate::billing::manual_invoice(&app, lea, "Beratung", 1000, "2026-01-01").await.unwrap();
    leaver.post("/tickets", "subject=Frage&body=Geheim").await;
    // A subject is one short line, and new tickets per day have an end.
    let long = format!("subject={}&body=x", "a".repeat(151));
    let wordy = format!("subject=x&body={}", "a".repeat(20_001));
    let own: i64 = sqlx::query_scalar("SELECT max(id) FROM tickets WHERE user_id = ?").bind(lea).fetch_one(&app.db).await.unwrap();
    assert_eq!(leaver.send("POST", &format!("/tickets/{own}"), &wordy, None).await.status, StatusCode::BAD_REQUEST, "a reply has the same limit");
    for wrong in ["subject=Hilfe%0D%0A%0D%0AIhr+Passwort+lautet&body=x", long.as_str(), wordy.as_str()] {
        assert_eq!(leaver.send("POST", "/tickets", wrong, None).await.status, StatusCode::BAD_REQUEST);
    }
    for _ in 0..19 {
        leaver.post("/tickets", "subject=Nochmal&body=x").await;
    }
    assert!(leaver.send("POST", "/tickets", "subject=Nochmal&body=x", None).await.body.contains("viele Tickets"));
    assert!(leaver.send("POST", "/profile/close", "current=supersecret1", None).await.body.contains("noch nicht geschlossen"), "an invoice is open");
    admin.post(&format!("/admin/invoices/{bill}/paid"), "").await;
    assert_eq!(leaver.post("/profile/close", "current=supersecret1").await, "/");
    assert_eq!(leaver.status("GET", "/dashboard").await, StatusCode::SEE_OTHER, "logged out");
    let left: (String, String, i64, i64) = sqlx::query_as(
        "SELECT email, name, (SELECT count(*) FROM tickets WHERE user_id = ?1), (SELECT count(*) FROM emails WHERE to_addr = 'lea@x.de') FROM users WHERE id = ?1",
    )
    .bind(lea).fetch_one(&app.db).await.unwrap();
    assert_eq!(left, (format!("closed-{lea}@invalid"), format!("#{lea}"), 0, 0));
    let told: i64 = sqlx::query_scalar("SELECT count(*) FROM events WHERE event = 'client.closed' AND json_extract(data, '$.client_id') = ?").bind(lea).fetch_one(&app.db).await.unwrap();
    assert_eq!(told, 1, "a connected system learns that it has to delete this client");
    assert!(admin.page(&format!("/invoices/{bill}")).await.contains("Lea Weg"), "the invoice keeps who it was written to");
    let closed_page = admin.page(&format!("/admin/clients/{lea}")).await;
    assert!(closed_page.contains("Konto ist geschlossen"));
    for booking in ["/credit", "/invoice", "/order", ""] {
        assert!(!closed_page.contains(&format!("action=\"/admin/clients/{lea}{booking}\"")), "no form that only leads to an error: {booking}");
        let refused = admin.send("POST", &format!("/admin/clients/{lea}{booking}"), "amount=5&note=x&description=x&product_id=1&name=Lea&email=lea%40x.de&company=&address=", None).await;
        assert!(refused.status == StatusCode::BAD_REQUEST && refused.body.contains("Konto ist geschlossen"), "{booking}");
    }
    let mut again = Browser::new(&app);
    assert!(!again.send("POST", "/login", "email=lea%40x.de&password=supersecret1", None).await.body.contains("Abmelden"));
    assert_eq!(again.post("/register", "name=Lea&email=lea%40x.de&password=supersecret1").await, "/dashboard", "the address is free again");
    assert_eq!((kim_email, kim_password), sqlx::query_as("SELECT email, password_hash FROM users WHERE id = 2").fetch_one(&app.db).await.unwrap());

    // An open invoice offers a code for banking apps once the bank details hold an IBAN; a paid one has none.
    let bank: String = sqlx::query_scalar("SELECT value FROM settings WHERE key = 'bank_details'").fetch_one(&app.db).await.unwrap();
    for (status, details, shown) in [("unpaid", "IBAN DE00", false), ("unpaid", "Acme\nIBAN DE02 1203 0000 0000 2020 51", true), ("paid", "IBAN DE02 1203 0000 0000 2020 51", false)] {
        sqlx::query("UPDATE settings SET value = ? WHERE key = 'bank_details'").bind(details).execute(&app.db).await.unwrap();
        let id: i64 = sqlx::query_scalar("SELECT id FROM invoices WHERE status = ? AND cancels IS NULL AND total_cents > 0 LIMIT 1").bind(status).fetch_one(&app.db).await.unwrap();
        let page = admin.page(&format!("/invoices/{id}")).await;
        assert_eq!(page.contains("class=\"qr\"") && page.contains("<svg"), shown, "{status} {details}");
        // The PDF draws the same code: as many dark squares as the code for exactly this transfer has.
        let (cents, prefix): (i64, String) = sqlx::query_as("SELECT total_cents, (SELECT value FROM settings WHERE key = 'invoice_prefix') FROM invoices WHERE id = ?").bind(id).fetch_one(&app.db).await.unwrap();
        let transfer = format!("BCD\n002\n1\nSCT\n\nAcme Hosting\nDE02120300000000202051\nEUR{}.{:02}\n\n\n{prefix}{id:05}", cents / 100, cents % 100);
        let dark = qrcode::QrCode::new(transfer).unwrap().to_colors().iter().filter(|c| **c == qrcode::Color::Dark).count();
        assert_eq!(admin.send("GET", &format!("/invoices/{id}/pdf"), "", None).await.body.matches(" re\n").count(), if shown { dark } else { 0 }, "PDF {status} {details}");
    }
    sqlx::query("UPDATE settings SET value = ? WHERE key = 'bank_details'").bind(bank).execute(&app.db).await.unwrap();

    // The invoice as a PDF: for its client and the admin, nobody else; mails about invoices carry it.
    let pdf = client.send("GET", &format!("{with_option}/pdf"), "", None).await;
    assert!(pdf.status == StatusCode::OK && pdf.body.starts_with("%PDF-1.4") && pdf.body.contains("/Type /Page "), "{}", &pdf.body[..pdf.body.len().min(300)]);
    // Several pages carry the heading ("Rechnung ...") and their number ("1 / 2") at the foot, spelled as the file does; a single page does not.
    assert!(!pdf.body.contains("<31202F20"));
    let (line, details): (i64, String) = sqlx::query_as("SELECT id, details FROM invoice_items WHERE invoice_id = 1 LIMIT 1").fetch_one(&app.db).await.unwrap();
    sqlx::query("UPDATE invoice_items SET details = ? WHERE id = ?").bind("25 GB\n".repeat(70)).bind(line).execute(&app.db).await.unwrap();
    let long = admin.send("GET", "/invoices/1/pdf", "", None).await.body;
    assert!(long.matches("/Type /Page ").count() == 2 && long.contains("<31202F2032>") && long.contains("<32202F2032>") && long.matches("<526563686E756E6720").count() == 3, "{}", long.matches("/Type /Page ").count());
    sqlx::query("UPDATE invoice_items SET details = ? WHERE id = ?").bind(details).bind(line).execute(&app.db).await.unwrap();
    assert_eq!(stranger.status("GET", "/invoices/1/pdf").await, StatusCode::NOT_FOUND);
    // A line break in a client's name does not start a line of its own in the document (here: a heading).
    sqlx::query("UPDATE users SET name = 'Kim' || char(10) || '# ZZTOP' WHERE id = 2").execute(&app.db).await.unwrap();
    let open: i64 = sqlx::query_scalar("SELECT max(id) FROM invoices WHERE user_id = 2 AND status = 'unpaid'").fetch_one(&app.db).await.unwrap();
    let forged = client.send("GET", &format!("/invoices/{open}/pdf"), "", None).await.body;
    assert!(forged.contains("5A5A544F50") && !forged.contains("<5A5A544F50>"), "the text is there, inside its line");
    // The tab the template itself puts before an amount still makes the right-hand column: an amount is a text of its own.
    assert!(forged.split('<').any(|text| text.split('>').next().is_some_and(|hex| hex.ends_with("2080") && hex.len() <= 24)), "amounts stand alone");
    sqlx::query("UPDATE users SET name = 'Kim' WHERE id = 2").execute(&app.db).await.unwrap();
    assert!(admin.send("GET", "/invoices/1/pdf", "", None).await.body.starts_with("%PDF"));
    // An open invoice says on paper where the money goes ("IBAN DE00", as the file spells it); a settled one does not.
    for (status, printed) in [("unpaid", true), ("paid", false)] {
        let id: i64 = sqlx::query_scalar("SELECT id FROM invoices WHERE status = ? AND cancels IS NULL LIMIT 1").bind(status).fetch_one(&app.db).await.unwrap();
        assert_eq!(admin.send("GET", &format!("/invoices/{id}/pdf"), "", None).await.body.contains("<4942414E2044453030>"), printed, "{status}");
    }
    // No e-invoice while the company's details are missing: the admin reads which, the client nothing.
    assert_eq!(client.status("GET", &format!("{with_option}/xml")).await, StatusCode::BAD_REQUEST);
    assert!(admin.page(&with_option).await.contains("Für eine E-Rechnung fehlen Angaben") && !client.page(&with_option).await.contains("E-Rechnung"));
    assert_eq!(stranger.status("GET", "/invoices/1/xml").await, StatusCode::NOT_FOUND);
    // The same for every address of a service, an invoice or a ticket, read from the source so
    // that a new one is covered too: what belongs to Kim gives a stranger nothing, with GET or POST.
    let source = std::fs::read_to_string("src/web/client.rs").unwrap();
    let mut swept = 0;
    for (table, prefix) in [("services", "/services/{id}"), ("invoices", "/invoices/{id}"), ("tickets", "/tickets/{id}")] {
        let ids: Vec<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT id FROM {table} WHERE user_id = 2"))).fetch_all(&app.db).await.unwrap();
        assert!(!ids.is_empty(), "{table}");
        for route in source.split(".route(\"").skip(1).map(|rest| rest.split('"').next().unwrap()).filter(|route| route.starts_with(prefix)) {
            for id in &ids {
                let path: String = route.replacen("{id}", &id.to_string(), 1).split('/').map(|part| if part.starts_with('{') { "1" } else { part }).collect::<Vec<_>>().join("/");
                for method in ["GET", "POST"] {
                    let reply = stranger.send(method, &path, "", Some("http://test")).await;
                    assert!(reply.status != StatusCode::OK && reply.status != StatusCode::SEE_OTHER, "stranger: {method} {path} -> {}", reply.status);
                    swept += 1;
                }
            }
        }
    }
    assert!(swept > 20, "the addresses were not found");
    let attached: i64 = sqlx::query_scalar("SELECT count(*) FROM emails WHERE invoice_id IS NOT NULL AND subject LIKE 'Neue Rechnung%'").fetch_one(&app.db).await.unwrap();
    assert!(attached > 0);

    // News: the menu links to them once there are some, and the client area points to a fresh post.
    assert!(!visitor.page("/").await.contains("href=\"/news\""));
    admin.post("/admin/news", "title=Wartung+am+Sonntag&body=Von+2+bis+4+Uhr.%0A%3Cb%3EKurz%3C%2Fb%3E").await;
    assert!(visitor.page("/").await.contains("href=\"/news\""));
    let news = visitor.page("/news").await;
    assert!(news.contains("Wartung am Sonntag") && news.contains("&lt;b&gt;Kurz") && !news.contains("<b>Kurz"), "{news}");
    assert!(client.page("/dashboard").await.contains("Wartung am Sonntag"));
    assert_eq!(client.send("POST", "/admin/news", "title=x&body=y", None).await.status, StatusCode::FORBIDDEN);
    // A post can be corrected: the form comes filled, the change shows, a client may not.
    assert!(admin.page("/admin/news/1").await.contains("value=\"Wartung am Sonntag\""));
    assert_eq!(client.send("POST", "/admin/news/1", "title=x&body=y", None).await.status, StatusCode::FORBIDDEN);
    assert_eq!(admin.send("POST", "/admin/news/99", "title=x&body=y", Some("http://test")).await.status, StatusCode::NOT_FOUND);
    assert_eq!(admin.post("/admin/news/1", "title=Wartung+am+Montag&body=Von+2+bis+4+Uhr.").await, "/admin/news");
    assert!(visitor.page("/news").await.contains("Wartung am Montag") && !client.page("/dashboard").await.contains("Wartung am Sonntag"));
    admin.post("/admin/news/1", "title=Wartung+am+Sonntag&body=Von+2+bis+4+Uhr.").await;
    admin.post("/admin/news/1/delete", "").await;
    assert!(!client.page("/dashboard").await.contains("Wartung am Sonntag"));
    admin.post("/admin/news", "title=Neu&body=Text").await;

    // Help articles: public with a search, written and changed by the team.
    assert!(!visitor.page("/").await.contains("href=\"/help\""));
    assert_eq!(client.send("POST", "/admin/help", "title=x&body=y", None).await.status, StatusCode::FORBIDDEN);
    assert_eq!(admin.send("POST", "/admin/help", "title=+&body=y", None).await.status, StatusCode::BAD_REQUEST);
    admin.post("/admin/help", "title=Postfach+einrichten&body=Server%3A+mail.x.de%0A%3Cb%3EPort%3C%2Fb%3E+993").await;
    admin.post("/admin/help", "title=100%25+Rabatt%3F&body=Gibt+es+nicht.").await;
    assert!(visitor.page("/").await.contains("href=\"/help\"") && client.page("/dashboard").await.contains("href=\"/help\">Hilfe-Artikeln"));
    let found = visitor.page("/help?q=PORT+postfach").await;
    assert!(found.contains("Postfach einrichten") && !found.contains("Rabatt"), "{found}");
    assert!(visitor.page("/help?q=%25").await.contains("Rabatt") && !visitor.page("/help?q=%25").await.contains("Postfach"), "% is a letter, not a wildcard");
    assert!(visitor.page("/help?q=gibtsnicht").await.contains("Kein Artikel gefunden"));
    admin.post("/admin/help", "title=%C3%84nderung+der+Adresse&body=Im+Profil.").await;
    assert!(visitor.page("/help?q=%C3%A4nderung").await.contains("nderung der Adresse") && visitor.page("/help?q=%C3%84NDERUNG").await.contains("nderung der Adresse"), "umlauts are found in either case");
    sqlx::query("DELETE FROM help WHERE body = 'Im Profil.'").execute(&app.db).await.unwrap();
    let article = visitor.page("/help/1").await;
    assert!(article.contains("mail.x.de") && article.contains("&lt;b&gt;Port") && !article.contains("<b>Port"), "{article}");
    assert_eq!(visitor.status("GET", "/help/99").await, StatusCode::NOT_FOUND);
    assert!(admin.page("/admin/help/1").await.contains("mail.x.de"));
    admin.post("/admin/help/1", "title=Postfach+einrichten&body=Server%3A+post.x.de").await;
    assert!(visitor.page("/help/1").await.contains("post.x.de"));
    admin.post("/admin/help/2/delete", "").await;
    assert_eq!(visitor.status("GET", "/help/2").await, StatusCode::NOT_FOUND);

    // The admin's lists can be searched: by client, by what the row says, by number.
    let found = admin.page("/admin/invoices?q=kim").await;
    assert!(found.contains("/invoices/1\"") && found.contains("value=\"kim\""), "{found}");
    // How an invoice was paid is said in words, not with the value stored for it.
    let stored: Vec<String> = sqlx::query_scalar("SELECT DISTINCT gateway FROM invoices WHERE gateway IS NOT NULL").fetch_all(&app.db).await.unwrap();
    assert!(stored.contains(&"manual".to_owned()) && stored.contains(&"credit".to_owned()), "{stored:?}");
    assert!(found.contains("<td>von Hand als bezahlt markiert</td>") && found.contains("<td>mit Guthaben</td>") && !found.contains("<td>manual</td>") && !found.contains("<td>credit</td>"), "{found}");
    assert!(!admin.page("/admin/invoices?q=niemand").await.contains("/invoices/1\""));
    let numbered = admin.page("/admin/invoices?q=RE-00002").await;
    assert!(numbered.contains("/invoices/2\"") && !numbered.contains("/invoices/1\""), "{numbered}");
    assert!(admin.page("/admin/tickets?q=hilfe").await.contains("/tickets/1\"") && !admin.page("/admin/tickets?q=xyz").await.contains("/tickets/1\""));
    assert!(admin.page("/admin/services?q=opt.de").await.contains("Keine") || admin.page("/admin/services?q=kim").await.contains("/services/1\""));

    // The overview tells a new operator what is still missing, and stops once it is all there.
    let overview = admin.page("/admin").await;
    assert!(overview.contains("Erste Schritte") && overview.contains("Rechtstexte") && overview.contains("Wohin das Team"), "{overview}");

    // A client with more than a page of invoices reaches the older ones.
    sqlx::query("INSERT INTO invoices (user_id, total_cents, tax_cents, tax_rate_bp, small_business, due_date) WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60) SELECT (SELECT user_id FROM invoices WHERE id = 1), 100, 0, 0, 0, '2020-01-01' FROM n")
        .execute(&app.db).await.unwrap();
    assert_eq!(client.status("GET", "/dashboard?page=9223372036854775807").await, StatusCode::OK, "a page far beyond the end is just empty");
    let first = client.page("/dashboard").await;
    assert!(first.contains("dashboard?page=2&") && !first.contains("/invoices/1\""), "the oldest invoice is not on page 1");
    let second = client.page("/dashboard?page=2").await;
    assert!(second.contains("/invoices/1\"") && second.contains("dashboard?page=1&") && !second.contains("page=3"), "{second}");
    assert_eq!(client.page("/profile/export").await.matches("\"due_date\": \"2020-01-01\"").count(), 60, "the export has every page");
    // Those sixty are long overdue; the overview says how much of the unpaid money that is.
    let owed: i64 = sqlx::query_scalar("SELECT sum(total_cents) FROM invoices WHERE status = 'unpaid' AND due_date = '2020-01-01'").fetch_one(&app.db).await.unwrap();
    let overview = admin.page("/admin").await;
    assert!(owed > 0 && overview.contains("davon überfällig") && overview.contains("davon überfällig") && overview.contains(&crate::i18n::money("de", owed)), "{owed} {overview}");
    // Its link leads to just those: the list knows "past due" as a status of its own.
    let late: i64 = sqlx::query_scalar("SELECT min(id) FROM invoices WHERE due_date = '2020-01-01'").fetch_one(&app.db).await.unwrap();
    sqlx::query("UPDATE invoices SET due_date = '2999-01-01' WHERE id = ?").bind(late).execute(&app.db).await.unwrap();
    assert!(overview.contains("/admin/invoices?status=past+due"));
    let overdue = admin.page(&format!("/admin/invoices?status=past+due&q={late}")).await;
    assert!(!overdue.contains(&format!("/invoices/{late}\"")) && admin.page(&format!("/admin/invoices?status=unpaid&q={late}")).await.contains(&format!("/invoices/{late}\"")), "one not yet due is unpaid, not overdue");
    assert!(admin.page(&format!("/admin/invoices?status=past+due&q={}", late + 1)).await.contains(&format!("/invoices/{}\"", late + 1)));
    sqlx::query("DELETE FROM invoices WHERE due_date IN ('2020-01-01', '2999-01-01')").execute(&app.db).await.unwrap();

    // Bank transfers: a statement line with an open invoice's number and exact amount pays it;
    // a longer number, another amount or a stranger's line pays nothing.
    let written = admin.post("/admin/clients/2/invoice", "description=Einrichtung&amount=1234%2C50").await;
    let id: i64 = written.trim_start_matches("/invoices/").parse().unwrap();
    let number = crate::settings::invoice_number(&crate::settings::load(&app.db).await.unwrap(), id);
    let statement = format!("02.01.2027;Kim;{number};234,50\n31.12.2026;Fremd;{number}0;1.234,50\n30.12.2026;Kim GmbH;Rechnung {};1.234,50;EUR\n", number.to_lowercase());
    assert_eq!(client.send("POST", "/admin/bank", "lines=x", None).await.status, StatusCode::FORBIDDEN);
    let booked = admin.send("POST", "/admin/bank", &format!("lines={}", statement.replace(';', "%3B").replace('\n', "%0D%0A").replace(' ', "+")), None).await;
    assert!(booked.status == StatusCode::OK && booked.body.contains("Als bezahlt gebuchte Rechnungen: 1") && booked.body.contains("Fremd") && !booked.body.contains("Kim GmbH"), "{}", booked.body);
    let paid: (String, String) = sqlx::query_as("SELECT status, gateway FROM invoices WHERE id = ?").bind(id).fetch_one(&app.db).await.unwrap();
    assert_eq!(paid, ("paid".into(), "bank".into()));

    // The cart: products put aside, one taken out again, the rest ordered with one invoice.
    assert!(!client.page("/dashboard").await.contains("href=\"/cart\""));
    for form in ["label=cart-a.de&cart=1", "label=cart-b.de&cart=1"] {
        assert_eq!(client.post("/order/2", form).await, "/cart");
    }
    assert_eq!(client.post("/order/1", "cart=1&option_999=1").await, "/cart");
    assert_eq!(client.send("POST", "/order/2", "label=&cart=1", None).await.status, StatusCode::BAD_REQUEST, "the product's question still wants an answer");
    let cart = client.page("/cart").await;
    assert!(cart.contains("cart-a.de") && cart.contains("cart-b.de") && cart.contains("Warenkorb (3)"), "{cart}");
    let first: i64 = sqlx::query_scalar("SELECT min(id) FROM cart").fetch_one(&app.db).await.unwrap();
    stranger.post(&format!("/cart/{first}/remove"), "").await;
    assert!(client.page("/cart").await.contains("cart-a.de"), "only its owner empties a cart");
    client.post(&format!("/cart/{first}/remove"), "").await;
    // A product taken out of the shop while it lies in the cart: the refusal names it, in German.
    sqlx::query("UPDATE products SET active = 0 WHERE id = 2").execute(&app.db).await.unwrap();
    let gone = client.send("POST", "/cart", "", None).await;
    let product: String = sqlx::query_scalar("SELECT name FROM products WHERE id = 2").fetch_one(&app.db).await.unwrap();
    assert!(gone.status == StatusCode::BAD_REQUEST && gone.body.contains(&format!("{product} ist nicht mehr erh\u{e4}ltlich")), "{}", gone.body);
    sqlx::query("UPDATE products SET active = 1 WHERE id = 2").execute(&app.db).await.unwrap();
    let ordered = client.post("/cart", "").await;
    let cart_invoice: i64 = ordered.trim_start_matches("/invoices/").parse().unwrap();
    let lines: Vec<String> = sqlx::query_scalar("SELECT s.label FROM invoice_items i JOIN services s ON s.id = i.service_id WHERE i.invoice_id = ? ORDER BY i.id")
        .bind(cart_invoice).fetch_all(&app.db).await.unwrap();
    assert_eq!(lines, ["cart-b.de", ""]);
    // Ending one of the two alone would void the invoice, and with it the other.
    let one: i64 = sqlx::query_scalar("SELECT service_id FROM invoice_items WHERE invoice_id = ? ORDER BY id").bind(cart_invoice).fetch_one(&app.db).await.unwrap();
    assert_eq!(admin.send("POST", &format!("/admin/services/{one}/terminate"), "", Some("http://test")).await.status, StatusCode::BAD_REQUEST);
    assert!(client.page("/cart").await.contains("Warenkorb ist leer") && client.page(&ordered).await.contains("cart-b.de"));
    assert_eq!(client.send("POST", "/cart", "", None).await.status, StatusCode::BAD_REQUEST, "an empty cart orders nothing");
    // A second click that read the cart before the first one emptied it orders nothing either.
    let (owner, before): (i64, i64) = sqlx::query_as("SELECT user_id, (SELECT count(*) FROM invoices) FROM invoices WHERE id = ?").bind(cart_invoice).fetch_one(&app.db).await.unwrap();
    let twice = [crate::billing::Line { product_id: 1, label: String::new(), options: vec![] }];
    assert!(crate::billing::order_lines(&app, owner, &twice, "2026-01-01", "", true).await.is_err());
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM invoices").fetch_one(&app.db).await.unwrap(), before);
    admin.post(&format!("/admin/invoices/{cart_invoice}/cancel"), "").await;

    // Every admin page renders.
    for path in [
        "/admin", "/admin/invoices", "/admin/invoices?status=paid&page=1", "/admin/services?status=active",
        "/admin/tickets", "/admin/clients", "/admin/clients/2", "/admin/products", "/admin/emails",
        "/admin/news", "/admin/help", "/help", "/admin/cancellations", "/admin/sepa", "/news", "/cancel", "/admin/bank",
        "/admin/clients?page=2", "/admin/log?page=2", "/admin/invoices?page=2&q=kim", "/admin/tickets?page=2", "/admin/services?page=2",
    ] {
        admin.page(path).await;
    }
    admin.post("/admin/run", "").await;
    assert!(admin.page("/admin/emails").await.contains("Neue Rechnung RE-00001"));

    // Profile and password change: other sessions die, this one continues.
    let mut phone = Browser::new(&app);
    phone.post("/login", "email=kim%40x.de&password=supersecret1").await;
    client.post("/profile", "name=Kim+K&company=KK+GmbH&address=Weg+1%0A50667+K%C3%B6ln").await;
    // A second address for invoices: checked, shown again, part of the data export.
    let profile = "name=Kim+K&company=KK+GmbH&address=Weg+1%0A50667+K%C3%B6ln&invoice_email=";
    assert_eq!(client.send("POST", "/profile", &format!("{profile}keine+adresse"), None).await.status, StatusCode::BAD_REQUEST);
    client.post("/profile", &format!("{profile}buch%40kk.de")).await;
    assert!(client.page("/profile").await.contains("value=\"buch@kk.de\""));
    let export: serde_json::Value = serde_json::from_str(&client.page("/profile/export").await).unwrap();
    assert_eq!(export["profile"]["invoice_email"], "buch@kk.de");
    // The admin sees and changes it; a form without the field leaves it alone.
    assert!(admin.page("/admin/clients/2").await.contains("value=\"buch@kk.de\""));
    admin.post("/admin/clients/2", "name=Kim+K&email=kim%40x.de&company=KK+GmbH&address=Weg+1%0A50667+K%C3%B6ln").await;
    assert!(client.page("/profile").await.contains("value=\"buch@kk.de\""));
    admin.post("/admin/clients/2", "name=Kim+K&email=kim%40x.de&company=KK+GmbH&address=Weg+1%0A50667+K%C3%B6ln&invoice_email=fibu%40kk.de").await;
    assert!(client.page("/profile").await.contains("value=\"fibu@kk.de\""));
    client.post("/profile", profile).await;
    assert!(client.page("/profile").await.contains("KK GmbH"));
    let open = admin.post("/admin/clients/2/invoice", "description=Offen&amount=1").await;
    assert!(client.page(&open).await.contains("50667 Köln"), "umlauts survive the round trip");
    assert!(admin.page(&open).await.contains("KK GmbH"));
    assert!(!client.page("/invoices/1").await.contains("KK GmbH"), "a paid invoice keeps the details it was issued with");
    let wrong = client.send("POST", "/profile/password", "current=nope&password=anothersecret1", None).await;
    assert!(wrong.body.contains("stimmt nicht"));
    assert_eq!(client.post("/profile/password", "current=supersecret1&password=anothersecret1").await, "/profile");
    client.page("/dashboard").await;
    assert_eq!(phone.send("GET", "/dashboard", "", None).await.location, "/login");

    // Forgotten password.
    stranger.page("/forgot").await;
    let sent = stranger.send("POST", "/forgot", "email=kim%40x.de", None).await;
    assert!(sent.body.contains("unterwegs"));
    let mail: String = sqlx::query_scalar("SELECT body FROM emails WHERE subject = 'Passwort zurücksetzen'")
        .fetch_one(&app.db).await.unwrap();
    let link = mail.split("http://test").nth(1).unwrap().split_whitespace().next().unwrap().to_owned();
    assert!(stranger.page(&link).await.contains("name=\"password\""));
    assert!(stranger.page("/reset/bogus").await.contains("ungültig"));
    assert_eq!(stranger.post(&link, "password=thirdsecret123").await, "/login");
    assert!(stranger.page(&link).await.contains("ungültig"), "reset links work once");
    assert_eq!(phone.post("/login", "email=kim%40x.de&password=thirdsecret123").await, "/dashboard");
    // A link from a mail leads to the login and from there to the page it named; never to another site.
    let mut mail = Browser::new(&app);
    assert_eq!(mail.send("POST", "/profile", "", Some("http://test")).await.location, "/login");
    assert_eq!(mail.cookie, "", "a form that was sent is not remembered");
    for next in ["//evil.example", "https:evil.example", "/%5Cevil.example", "/invoices/1?x=//evil.example", "/invoices?x=1;Path=/"] {
        mail.cookie = format!("next={next}");
        assert_eq!(mail.post("/login", "email=kim%40x.de&password=thirdsecret123").await, "/dashboard", "{next}");
    }
    mail.cookie.clear();
    assert_eq!(mail.send("GET", "/invoices/1", "", None).await.location, "/login");
    assert_eq!(mail.cookie, "next=/invoices/1");
    assert!(mail.send("POST", "/login", "email=kim%40x.de&password=nope", Some("http://test")).await.body.contains("role=\"alert\""));
    assert_eq!(mail.post("/login", "email=kim%40x.de&password=thirdsecret123").await, "/invoices/1");
    // A filtered list is remembered with its filter.
    let mut list = Browser::new(&app);
    assert_eq!(list.send("GET", "/admin/invoices?status=unpaid&q=RE-1", "", None).await.location, "/login");
    assert_eq!(list.post("/login", "email=kim%40x.de&password=thirdsecret123").await, "/admin/invoices?status=unpaid&q=RE-1");
    // "Order" in the shop without an account: signing up leads to the order form.
    let mut new = Browser::new(&app);
    assert_eq!(new.send("GET", "/order/1", "", None).await.location, "/login");
    assert_eq!(new.post("/register", "name=Neu&email=neu%40x.de&password=supersecret1").await, "/order/1");

    // Two-factor login: set up with a code from the app, then the password alone no longer logs in.
    assert_eq!(phone.post("/profile/2fa/start", "").await, "/profile");
    let secret: String = sqlx::query_scalar("SELECT totp_pending FROM users WHERE email = 'kim@x.de'").fetch_one(&app.db).await.unwrap();
    let setup = phone.page("/profile").await;
    assert!(setup.contains(&secret) && setup.contains("<svg"));
    let wrong = phone.send("POST", "/profile/2fa/confirm", "code=000000&current=thirdsecret123", None).await;
    assert!(wrong.body.contains("Der Code stimmt nicht"));
    let now = crate::auth::now_unix().unwrap();
    // The right code without the password is not enough: a session alone must not switch it on.
    let no_password = phone.send("POST", "/profile/2fa/confirm", &format!("code={}", crate::totp::current(&secret, now)), None).await;
    assert_ne!(no_password.status, StatusCode::SEE_OTHER);
    assert!(!phone.page("/profile").await.contains("Zwei-Faktor-Anmeldung ist an"));
    phone.post("/profile/2fa/confirm", &format!("code={}&current=thirdsecret123", crate::totp::current(&secret, now))).await;
    assert!(phone.page("/profile").await.contains("Zwei-Faktor-Anmeldung ist an"));
    let mut laptop = Browser::new(&app);
    let asked = laptop.send("POST", "/login", "email=kim%40x.de&password=thirdsecret123", None).await;
    assert!(asked.status == StatusCode::OK && asked.body.contains("6-stelligen Code"));
    // The code used for setup is spent, so the next login uses the following one.
    let next = crate::totp::current(&secret, now + 30);
    assert_eq!(laptop.post("/login", &format!("email=kim%40x.de&password=thirdsecret123&code={next}")).await, "/dashboard");
    assert!(admin.page("/admin/clients/2").await.contains("/admin/clients/2/no-2fa"));
    admin.post("/admin/clients/2/no-2fa", "").await;
    assert_eq!(Browser::new(&app).post("/login", "email=kim%40x.de&password=thirdsecret123").await, "/dashboard");

    // Webhooks of gateways that are off don't exist.
    assert_eq!(stranger.status("POST", "/gateways/stripe/webhook").await, StatusCode::NOT_FOUND);
    assert_eq!(stranger.status("POST", "/gateways/nope/webhook").await, StatusCode::NOT_FOUND);

    // Static files: only plain names from the static directory.
    assert!(stranger.page("/static/app.css").await.contains("--ink"));
    for path in ["/static/nope.css", "/static/..%2FCargo.toml", "/static/app.rs"] {
        assert_eq!(stranger.status("GET", path).await, StatusCode::NOT_FOUND, "{path}");
    }

    // An admin looks at the system as a client: the client's rights, not the admin's, and it is logged.
    assert_eq!(laptop.send("POST", "/admin/clients/2/login-as", "", None).await.status, StatusCode::FORBIDDEN, "a client cannot");
    assert_eq!(admin.send("POST", "/admin/clients/1/login-as", "", None).await.status, StatusCode::BAD_REQUEST, "not as a team member");
    assert_eq!(admin.send("POST", "/admin/clients/999/login-as", "", None).await.status, StatusCode::NOT_FOUND);
    // A closed account ('' = no password) is nobody's to act for.
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM users WHERE id = 2").fetch_one(&app.db).await.unwrap();
    sqlx::query("UPDATE users SET password_hash = '' WHERE id = 2").execute(&app.db).await.unwrap();
    assert!(admin.send("POST", "/admin/clients/2/login-as", "", None).await.body.contains("Konto ist geschlossen"));
    sqlx::query("UPDATE users SET password_hash = ? WHERE id = 2").bind(hash).execute(&app.db).await.unwrap();
    let old_cookie = admin.cookie.clone();
    assert!(admin.page("/admin/clients/2").await.contains("/admin/clients/2/login-as"));
    assert_eq!(admin.post("/admin/clients/2/login-as", "").await, "/dashboard");
    assert!(admin.page("/profile").await.contains("kim@x.de"));
    assert_eq!(admin.status("GET", "/admin").await, StatusCode::FORBIDDEN);
    let mut old = Browser::new(&app);
    old.cookie = old_cookie;
    assert_eq!(old.send("GET", "/admin", "", None).await.location, "/login", "the admin's own session ended");
    let noted: i64 = sqlx::query_scalar("SELECT count(*) FROM activity WHERE text LIKE '%#2%' AND user_id = 1 AND (text LIKE 'Logged in as%' OR text LIKE 'Als Kunde%')").fetch_one(&app.db).await.unwrap();
    assert_eq!(noted, 1);

    // Logout.
    assert_eq!(admin.post("/logout", "").await, "/");
    assert_eq!(admin.send("GET", "/dashboard", "", None).await.location, "/login");

}

/// A signed Stripe event pays exactly the invoice it names, and only with the right amount.
#[tokio::test]
async fn api_reads_one_service() {
    let app = crate::test_app().await;
    let (mut admin, mut script) = (Browser::new(&app), Browser::new(&app));
    admin.post("/register", "name=Admin&email=a%40x.de&password=supersecret1").await;
    sqlx::query("UPDATE users SET is_admin = 1 WHERE id = 1").execute(&app.db).await.unwrap();
    sqlx::query("INSERT INTO products (name, price_cents, cycle, module) VALUES ('Web S', 500, 'monthly', 'manual')").execute(&app.db).await.unwrap();
    sqlx::query("INSERT INTO services (user_id, product_id, price_cents) VALUES (1, 1, 500), (1, 1, 500)").execute(&app.db).await.unwrap();
    let made = admin.send("POST", "/admin/api", "name=Books", Some("http://test")).await;
    script.bearer = made.body.split("id=\"new-token\">").nth(1).unwrap().split('<').next().unwrap().to_owned();
    let one: serde_json::Value = serde_json::from_str(&script.page("/api/v1/services/2").await).unwrap();
    assert!(one["id"] == 2 && one["email"] == "a@x.de" && one["product"] == "Web S", "{one}");
    assert_eq!(script.status("GET", "/api/v1/services/999").await, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn stripe_webhook_pays_the_invoice() {
    let app = crate::test_app().await;
    sqlx::query("INSERT INTO settings VALUES ('stripe_secret_key', 'sk_test'), ('stripe_webhook_secret', 'whsec_test')").execute(&app.db).await.unwrap();
    Browser::new(&app).post("/register", "name=Kim&email=kim%40x.de&password=supersecret1").await;
    let invoice = crate::billing::manual_invoice(&app, 1, "Setup", 1500, "2026-01-01").await.unwrap();
    let status = || async { sqlx::query_scalar::<_, String>("SELECT status FROM invoices WHERE id = ?").bind(invoice).fetch_one(&app.db).await.unwrap() };
    let event = |amount: i64| {
        format!(r#"{{"type":"checkout.session.completed","data":{{"object":{{"payment_status":"paid","client_reference_id":"{invoice}","amount_total":{amount}}}}}}}"#)
    };
    let hook = |body: String, signature: String| {
        let req = Request::builder().method("POST").uri("/gateways/stripe/webhook").header("stripe-signature", signature);
        super::router(app.clone()).oneshot(req.body(Body::from(body)).unwrap())
    };
    let now = webnoobs_module::unix_now();
    let signed = |body: &str, secret: &str, at: i64| webnoobs_module::sign(secret, at, body.as_bytes());

    assert_eq!(hook(event(1500), signed(&event(1500), "wrong", now)).await.unwrap().status(), StatusCode::BAD_REQUEST);
    assert_eq!(hook(event(1500), signed(&event(1500), "whsec_test", now - 3600)).await.unwrap().status(), StatusCode::BAD_REQUEST, "an old event is a replay");
    assert_eq!(hook(event(1), signed(&event(1), "whsec_test", now)).await.unwrap().status(), StatusCode::OK);
    assert_eq!(status().await, "unpaid", "the amount has to match");
    assert_eq!(hook(event(1500), signed(&event(1500), "whsec_test", now)).await.unwrap().status(), StatusCode::OK);
    assert_eq!(status().await, "paid");

    // Money for an invoice that was cancelled meanwhile is not lost in silence: the team is told.
    let late = crate::billing::manual_invoice(&app, 1, "Late", 700, "2026-01-01").await.unwrap();
    crate::billing::cancel_invoice(&app, late, None).await.unwrap();
    let body = event(700).replace(&format!("\"{invoice}\""), &format!("\"{late}\""));
    for _ in 0..2 {
        // The gateway repeats the event: the team still hears of it once.
        assert_eq!(hook(body.clone(), signed(&body, "whsec_test", now)).await.unwrap().status(), StatusCode::OK);
    }
    let noted: i64 = sqlx::query_scalar("SELECT count(*) FROM activity WHERE text LIKE '%which is cancelled%'").fetch_one(&app.db).await.unwrap();
    assert_eq!(noted, 1);

    // Nor is a second payment: the invoice went through the bank, then the card payment arrives too.
    let double = crate::billing::manual_invoice(&app, 1, "Twice", 900, "2026-01-01").await.unwrap();
    crate::billing::mark_paid(&app, double, "bank", None).await.unwrap();
    let body = event(900).replace(&format!("\"{invoice}\""), &format!("\"{double}\""));
    for _ in 0..2 {
        assert_eq!(hook(body.clone(), signed(&body, "whsec_test", now)).await.unwrap().status(), StatusCode::OK);
    }
    // Stripe repeating the event for the invoice it paid itself is no second payment.
    assert_eq!(hook(event(1500), signed(&event(1500), "whsec_test", now)).await.unwrap().status(), StatusCode::OK);
    let noted: i64 = sqlx::query_scalar("SELECT count(*) FROM activity WHERE text LIKE '%arrived twice%'").fetch_one(&app.db).await.unwrap();
    assert_eq!(noted, 1);
    // But Stripe reporting another payment for that invoice is one: two checkout pages, both paid.
    sqlx::query("UPDATE invoices SET payment_ref = 'pi_first' WHERE id = ?").bind(invoice).execute(&app.db).await.unwrap();
    let body = event(1500).replace("\"client_reference_id\"", "\"payment_intent\": \"pi_second\", \"client_reference_id\"");
    assert!(body.contains("pi_second"), "{body}");
    assert_eq!(hook(body.clone(), signed(&body, "whsec_test", now)).await.unwrap().status(), StatusCode::OK);
    let noted: i64 = sqlx::query_scalar("SELECT count(*) FROM activity WHERE text LIKE '%arrived twice%'").fetch_one(&app.db).await.unwrap();
    assert_eq!(noted, 2);
}

/// Stripe keeps the payment method of the first checkout; later invoices are charged to it on
/// their due date, once. Runs against a stand-in for Stripe's API that records what it is sent.
#[tokio::test]
async fn api_writes_a_one_off_invoice() {
    let app = crate::test_app().await;
    let (mut admin, mut client, mut script) = (Browser::new(&app), Browser::new(&app), Browser::new(&app));
    admin.post("/register", "name=Admin&email=a%40x.de&password=supersecret1").await;
    client.post("/register", "name=Kim&email=kim%40x.de&password=supersecret1").await;
    sqlx::query("UPDATE users SET is_admin = 1 WHERE id = 1").execute(&app.db).await.unwrap();
    let made = admin.send("POST", "/admin/api", "name=Books", Some("http://test")).await;
    script.bearer = made.body.split("id=\"new-token\">").nth(1).unwrap().split('<').next().unwrap().to_owned();
    // For work billed from another system.
    let written = script.send("POST", "/api/v1/invoices", r#"{"client_id": 2, "description": "Two hours of migration", "amount_cents": 15000}"#, None).await;
    let id = serde_json::from_str::<serde_json::Value>(&written.body).unwrap()["invoice_id"].as_i64().expect(&written.body);
    assert!(client.page(&format!("/invoices/{id}")).await.contains("Two hours of migration"));
    // A line break in the description would cost the PDF's line its amount: the document has one line.
    let broken = script.send("POST", "/api/v1/invoices", r#"{"client_id": 2, "description": "Server move\n2 hours", "amount_cents": 15000}"#, None).await;
    let broken = serde_json::from_str::<serde_json::Value>(&broken.body).unwrap()["invoice_id"].as_i64().expect(&broken.body);
    assert!(client.page(&format!("/invoices/{broken}")).await.contains("Server move 2 hours"));
    assert!(script.send("POST", "/api/v1/tickets", r#"{"client_id": 2, "subject": "Maintenance\nSaturday", "message": "x"}"#, None).await.status.is_client_error());
    for wrong in [r#"{"client_id": 2, "description": " ", "amount_cents": 100}"#, r#"{"client_id": 2, "description": "x", "amount_cents": 0}"#, r#"{"client_id": 2, "description": "x", "amount_cents": 9000000000000000000}"#, r#"{"client_id": 999, "description": "x", "amount_cents": 100}"#] {
        let refused = script.send("POST", "/api/v1/invoices", wrong, None).await;
        assert!(refused.status.is_client_error() && !refused.body.contains("9.99"), "{wrong}: {}", refused.body);
    }
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM invoices").fetch_one(&app.db).await.unwrap(), 2);
}

#[tokio::test]
async fn saved_payment_method_pays_due_invoices() {
    use axum::extract::Path;
    use axum::routing::{delete, get, post};
    use axum::{Form, Json};
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    let calls: Arc<Mutex<Vec<String>>> = Arc::default();
    let (a, b, c, d) = (calls.clone(), calls.clone(), calls.clone(), calls.clone());
    let stripe = Router::new()
        .route("/v1/checkout/sessions", post(move |body: String| async move {
            a.lock().unwrap().push(format!("checkout {body}"));
            Json(json!({ "url": "https://pay.test/session" }))
        }))
        .route("/v1/customers/{customer}/payment_methods", get(|Path(customer): Path<String>, axum::extract::RawQuery(query): axum::extract::RawQuery| async move {
            // The newest method is a bank debit, which takes days; asked for cards, Stripe lists the card.
            let card = query.unwrap_or_default().contains("type=card");
            if customer == "cus_debit_only" {
                return Json(json!({ "data": if card { json!([]) } else { json!([{ "id": "pm_debit" }]) } }));
            }
            Json(json!({ "data": [{ "id": if card { "pm_1" } else { "pm_debit" } }] }))
        }))
        .route("/v1/payment_intents", post(move |headers: axum::http::HeaderMap, Form(form): Form<HashMap<String, String>>| async move {
            let key = headers["idempotency-key"].to_str().unwrap().to_owned();
            b.lock().unwrap().push(format!("intent {key} {} {} {} {}", form["customer"], form["payment_method"], form["off_session"], form["metadata[invoice_id]"]));
            if form["amount"] == "999" {
                return Json(json!({ "error": { "message": "Your card was declined." } }));
            }
            Json(json!({ "id": "pi_auto", "status": "succeeded", "amount_received": form["amount"].parse::<i64>().unwrap() }))
        }))
        .route("/v1/refunds", post(move |headers: axum::http::HeaderMap, Form(form): Form<HashMap<String, String>>| async move {
            let key = headers["idempotency-key"].to_str().unwrap().to_owned();
            let amount = form.get("amount").map(|a| format!(" {a}")).unwrap_or_default();
            d.lock().unwrap().push(format!("refund {key} {}{amount}", form["payment_intent"]));
            if form["payment_intent"] == "pi_gone" {
                return Json(json!({ "error": { "message": "This payment has already been refunded." } }));
            }
            Json(json!({ "id": "re_1", "status": "succeeded" }))
        }))
        .route("/v1/customers/{customer}", delete(move |Path(customer): Path<String>| async move {
            c.lock().unwrap().push(format!("delete {customer}"));
            Json(json!({ "deleted": true }))
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, stripe).await.unwrap() });
    let last = || calls.lock().unwrap().last().cloned().unwrap_or_default();

    let app = crate::test_app().await;
    sqlx::query("INSERT INTO settings VALUES ('stripe_secret_key', 'sk_test'), ('stripe_webhook_secret', 'whsec_test'), ('stripe_api_base', ?)")
        .bind(&base).execute(&app.db).await.unwrap();
    let mut kim = Browser::new(&app);
    kim.post("/register", "name=Kim&email=kim%40x.de&password=supersecret1").await;
    let status = |id: i64| {
        let db = app.db.clone();
        async move { sqlx::query_as::<_, (String, Option<String>)>("SELECT status, gateway FROM invoices WHERE id = ?").bind(id).fetch_one(&db).await.unwrap() }
    };

    // First payment through the checkout page: Stripe is asked to keep the payment method.
    // An invoice that was overdue before any payment method was saved.
    let old = crate::billing::manual_invoice(&app, 1, "Old", 900, "2025-06-01").await.unwrap();
    let first = crate::billing::manual_invoice(&app, 1, "Setup", 1500, "2026-01-01").await.unwrap();
    assert_eq!(kim.post(&format!("/invoices/{first}/pay/stripe"), "").await, "https://pay.test/session");
    assert!(last().contains("customer_creation=always") && last().contains("setup_future_usage%5D=off_session"), "{}", last());
    let event: Value = json!({"type": "checkout.session.completed", "data": {"object": {
        "payment_status": "paid", "client_reference_id": first.to_string(), "amount_total": 1500, "customer": "cus_1", "payment_intent": "pi_first"}}});
    let body = event.to_string();
    let req = Request::builder().method("POST").uri("/gateways/stripe/webhook")
        .header("stripe-signature", webnoobs_module::sign("whsec_test", webnoobs_module::unix_now(), body.as_bytes()));
    assert_eq!(super::router(app.clone()).oneshot(req.body(Body::from(body)).unwrap()).await.unwrap().status(), StatusCode::OK);
    assert_eq!(status(first).await.0, "paid");
    assert!(kim.page("/profile").await.contains("Gespeichertes Zahlungsmittel"));
    // The profile announces the charge only where the billing run makes it.
    assert!(kim.page("/profile").await.contains("mit dem Sie zuletzt bezahlt haben"), "{}", kim.page("/profile").await);
    sqlx::query("INSERT INTO settings VALUES ('prepaid_only', '1')").execute(&app.db).await.unwrap();
    assert!(!kim.page("/profile").await.contains("mit dem Sie zuletzt bezahlt haben"));
    sqlx::query("DELETE FROM settings WHERE key = 'prepaid_only'").execute(&app.db).await.unwrap();

    // The next invoice: nothing before its due date (2026-01-15), then one charge, never a second.
    let second = crate::billing::manual_invoice(&app, 1, "Extra", 700, "2026-01-01").await.unwrap();
    let mail: String = sqlx::query_scalar("SELECT body FROM emails ORDER BY id DESC").fetch_one(&app.db).await.unwrap();
    assert!(mail.contains("gespeicherten Zahlungsmittel"), "{mail}");
    crate::billing::run(&app, "2026-01-14").await.unwrap();
    assert_eq!(status(second).await.0, "unpaid");
    // Page and PDF ("Zahlungsmittel") say so too, while the charge is still to come.
    assert!(kim.page(&format!("/invoices/{second}")).await.contains("buchen wir am F\u{e4}lligkeitstag"));
    assert!(kim.page(&format!("/invoices/{second}/pdf")).await.contains("5A61686C756E67736D697474656C"));
    // With a mandate on file the billing run leaves the card alone, so nothing is announced.
    sqlx::query("INSERT INTO mandates (user_id, iban, holder) VALUES (1, 'DE89370400440532013000', 'Kim')").execute(&app.db).await.unwrap();
    assert!(kim.page(&format!("/invoices/{second}")).await.contains("buchen wir am F\u{e4}lligkeitstag"), "a mandate counts only while direct debit is set up");
    sqlx::query("INSERT INTO settings VALUES ('sepa_creditor_id', 'DE98ZZZ09999999999'), ('sepa_iban', 'DE02120300000000202051')").execute(&app.db).await.unwrap();
    assert!(!kim.page(&format!("/invoices/{second}")).await.contains("buchen wir am F\u{e4}lligkeitstag"));
    sqlx::query("DELETE FROM mandates").execute(&app.db).await.unwrap();
    sqlx::query("DELETE FROM settings WHERE key LIKE 'sepa_%'").execute(&app.db).await.unwrap();
    // Nor after a direct debit came back: the run does not try the card then, so the page must not promise it.
    sqlx::query("UPDATE invoices SET sepa_file_id = 0 WHERE id = ?").bind(second).execute(&app.db).await.unwrap();
    assert!(!kim.page(&format!("/invoices/{second}")).await.contains("buchen wir am F\u{e4}lligkeitstag"));
    sqlx::query("UPDATE invoices SET sepa_file_id = NULL WHERE id = ?").bind(second).execute(&app.db).await.unwrap();
    assert_eq!(status(old).await.0, "unpaid", "saving a payment method is no consent to charge what was overdue before");
    crate::billing::run(&app, "2026-01-15").await.unwrap();
    assert_eq!(status(second).await, ("paid".into(), Some("stripe".into())));
    assert_eq!(last(), format!("intent webnoobs-invoice-{second} cus_1 pm_1 true {second}"));
    assert!(!kim.page(&format!("/invoices/{second}")).await.contains("buchen wir am F\u{e4}lligkeitstag"));
    crate::billing::run(&app, "2026-01-16").await.unwrap();
    assert_eq!(calls.lock().unwrap().iter().filter(|c| c.starts_with("intent")).count(), 1);

    // No charge for a term the client has cancelled (the service could not be ended yet, or the
    // team holds it), and none after a direct debit came back: that mail asks to pay another way.
    sqlx::query("INSERT INTO products (name, price_cents, cycle, module) VALUES ('Web', 1190, 'yearly', 'manual')").execute(&app.db).await.unwrap();
    sqlx::query("INSERT INTO services (user_id, product_id, status, price_cents, module, next_due, cancel_at_period_end) VALUES (1, 1, 'active', 1190, 'manual', '2026-01-15', 1)")
        .execute(&app.db).await.unwrap();
    let cancelled_term = crate::billing::manual_invoice(&app, 1, "Renewal", 1190, "2026-01-01").await.unwrap();
    sqlx::query("UPDATE invoice_items SET service_id = 1, period = '2027-01-15' WHERE invoice_id = ?").bind(cancelled_term).execute(&app.db).await.unwrap();
    let returned = crate::billing::manual_invoice(&app, 1, "Returned", 900, "2026-01-01").await.unwrap();
    sqlx::query("UPDATE invoices SET sepa_file_id = 0 WHERE id = ?").bind(returned).execute(&app.db).await.unwrap();
    // What this test is about is the charge, not the end of the service.
    sqlx::query("UPDATE services SET next_due = '2027-01-15'").execute(&app.db).await.unwrap();
    crate::billing::run(&app, "2026-01-16").await.unwrap();
    let intents = calls.lock().unwrap().iter().filter(|c| c.starts_with("intent")).cloned().collect::<Vec<_>>();
    assert_eq!(intents.len(), 1, "{intents:?}");
    assert_eq!((status(cancelled_term).await.0, status(returned).await.0), ("unpaid".to_string(), "unpaid".to_string()));
    sqlx::query("UPDATE invoices SET status = 'cancelled' WHERE id IN (?, ?)").bind(cancelled_term).bind(returned).execute(&app.db).await.unwrap();
    // Another invoice of that cancelled service (an upgrade for the time it still runs) is charged
    // as its mail says: only the term that never starts is left out, as for a direct debit.
    let upgrade = crate::billing::manual_invoice(&app, 1, "Upgrade", 300, "2026-01-01").await.unwrap();
    sqlx::query("UPDATE invoice_items SET service_id = 1 WHERE invoice_id = ?").bind(upgrade).execute(&app.db).await.unwrap();
    assert!(kim.page(&format!("/invoices/{upgrade}")).await.contains("buchen wir am F\u{e4}lligkeitstag"));
    crate::billing::run(&app, "2026-01-16").await.unwrap();
    assert_eq!(status(upgrade).await.0, "paid");

    // A declined charge: the invoice stays open and the client, who was told to do nothing, is told.
    let declined = crate::billing::manual_invoice(&app, 1, "Declined", 999, "2026-02-01").await.unwrap();
    let told = || {
        let db = app.db.clone();
        async move { sqlx::query_scalar::<_, i64>("SELECT count(*) FROM emails WHERE subject LIKE 'Zahlung fehlgeschlagen%' AND body LIKE '%9,99%'").fetch_one(&db).await.unwrap() }
    };
    crate::billing::run(&app, "2026-02-15").await.unwrap();
    assert_eq!((status(declined).await.0.as_str(), told().await), ("unpaid", 1));
    crate::billing::run(&app, "2026-02-16").await.unwrap();
    assert_eq!(told().await, 1, "tried once, told once");
    sqlx::query("UPDATE invoices SET status = 'cancelled' WHERE id = ?").bind(declined).execute(&app.db).await.unwrap();

    // Refunds: cancelling a paid invoice sends the money back through Stripe, once. If Stripe
    // refuses, the invoice stays as it is and the admin is told why.
    let mut boss = Browser::new(&app);
    boss.post("/register", "name=Boss&email=boss%40x.de&password=supersecret1").await;
    sqlx::query("UPDATE users SET is_admin = 1 WHERE email = 'boss@x.de'").execute(&app.db).await.unwrap();
    assert!(boss.page(&format!("/invoices/{second}")).await.contains("über den Zahlungsanbieter"));
    boss.post(&format!("/admin/invoices/{second}/refund"), "").await;
    assert_eq!(last(), format!("refund webnoobs-refund-{second} pi_auto"));
    assert_eq!(status(second).await.0, "cancelled");
    let logged: i64 = sqlx::query_scalar("SELECT count(*) FROM activity WHERE text LIKE '%über stripe erstattet%' OR text LIKE '%refunded through stripe%'").fetch_one(&app.db).await.unwrap();
    assert_eq!(logged, 1);
    sqlx::query("UPDATE invoices SET payment_ref = 'pi_gone' WHERE id = ?").bind(first).execute(&app.db).await.unwrap();
    let refused = boss.send("POST", &format!("/admin/invoices/{first}/refund"), "", None).await;
    assert!(refused.status == StatusCode::BAD_REQUEST && refused.body.contains("already been refunded"), "{}", refused.body);
    assert_eq!(status(first).await.0, "paid", "no refund, no cancellation");
    // A part goes back through Stripe with its amount; the invoice stays paid.
    sqlx::query("UPDATE invoices SET payment_ref = 'pi_part' WHERE id = ?").bind(first).execute(&app.db).await.unwrap();
    boss.post(&format!("/admin/invoices/{first}/refund-part"), "amount=1%2C00&reason=Outage").await;
    assert_eq!(last(), format!("refund webnoobs-refund-{first}-0 pi_part 100"));
    assert_eq!(status(first).await.0, "paid");

    // A later checkout reuses the customer; removing the method deletes it at Stripe too.
    let third = crate::billing::manual_invoice(&app, 1, "More", 100, "2026-01-01").await.unwrap();
    kim.post(&format!("/invoices/{third}/pay/stripe"), "").await;
    assert!(last().contains("customer=cus_1") && !last().contains("customer_creation"), "{}", last());
    kim.post("/profile/payment-method/remove", "").await;
    assert_eq!(last(), "delete cus_1");
    assert!(!kim.page("/profile").await.contains("Gespeichertes Zahlungsmittel"));
    crate::billing::run(&app, "2026-02-01").await.unwrap();
    assert_eq!(status(third).await.0, "unpaid", "nothing saved, nothing charged");

    // A client whose saved method is a bank debit only: the charge that was announced is reported
    // as failed, it does not just not happen.
    sqlx::query("UPDATE users SET pay_gateway = 'stripe', pay_customer = 'cus_debit_only'").execute(&app.db).await.unwrap();
    let fourth = crate::billing::manual_invoice(&app, 1, "More", 500, "2026-03-01").await.unwrap();
    crate::billing::run(&app, "2026-03-15").await.unwrap();
    assert_eq!(status(fourth).await.0, "unpaid");
    let told: i64 = sqlx::query_scalar("SELECT count(*) FROM activity WHERE text LIKE '%no card is saved%'").fetch_one(&app.db).await.unwrap();
    assert_eq!(told, 2, "one line each for the two open invoices");
}

/// A screen reader names a form field by its label; a field without one is just "edit text".
// shortcut: a field counts as labelled inside any open <label> or with aria-label / a matching for=;
// title= and aria-labelledby are not known, add them when a template needs one.
#[test]
fn every_form_field_has_a_label() {
    let (mut dirs, mut fields) = (vec![std::path::PathBuf::from("templates")], 0);
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            if path.extension().is_none_or(|ext| ext != "html") {
                continue;
            }
            let page = std::fs::read_to_string(&path).unwrap();
            for (at, _) in page.match_indices('<') {
                let tag = &page[at..at + page[at..].find('>').unwrap_or(0)];
                if !["<input", "<select", "<textarea"].iter().any(|name| tag.starts_with(name)) || tag.contains("type=\"hidden\"") || tag.contains("type=\"submit\"") {
                    continue;
                }
                fields += 1;
                let inside_label = page[..at].rfind("<label") > page[..at].rfind("</label>");
                let named_by_for = tag.split("id=\"").nth(1).and_then(|rest| rest.split('"').next()).is_some_and(|id| page.contains(&format!("for=\"{id}\"")));
                assert!(inside_label || named_by_for || tag.contains("aria-label"), "{}: no label for {tag}>", path.display());
            }
        }
    }
    assert!(fields > 50, "the templates were not found");
}

#[tokio::test]
async fn two_requests_side_by_side_count_as_two() {
    let app = crate::test_app().await;
    let mut kim = Browser::new(&app);
    kim.post("/register", "name=Kim&email=kim%40x.de&password=supersecret1").await;
    sqlx::query("INSERT INTO settings VALUES ('topup_min', '5')").execute(&app.db).await.unwrap();
    let mut twin = Browser::new(&app);
    twin.cookie = kim.cookie.clone();
    // A double click, or a script: both would find no open request and each write one.
    let (a, b) = tokio::join!(kim.post("/credit/topup", "amount=20"), twin.post("/credit/topup", "amount=20"));
    assert_eq!((a.as_str(), b.as_str()), ("/invoices/1", "/invoices/1"));
    let written: i64 = sqlx::query_scalar("SELECT count(*) FROM invoices").fetch_one(&app.db).await.unwrap();
    assert_eq!(written, 1);
}

#[tokio::test]
async fn clients_top_up_their_credit() {
    let app = crate::test_app().await;
    let mut kim = Browser::new(&app);
    kim.post("/register", "name=Kim&email=kim%40x.de&password=supersecret1").await;
    // Off until the host names a smallest amount.
    assert!(!kim.page("/dashboard").await.contains("/credit/topup"));
    assert_eq!(kim.send("POST", "/credit/topup", "amount=20", None).await.status, StatusCode::NOT_FOUND);
    sqlx::query("INSERT INTO settings VALUES ('topup_min', '5')").execute(&app.db).await.unwrap();
    assert!(kim.page("/dashboard").await.contains("mindestens 5,00 €"));
    for wrong in ["4,99", "10000,01", "abc", "-20", ""] {
        assert_eq!(kim.send("POST", "/credit/topup", &format!("amount={wrong}"), None).await.status, StatusCode::BAD_REQUEST, "{wrong}");
    }
    assert_eq!(kim.post("/credit/topup", "amount=20").await, "/invoices/1");
    assert_eq!(kim.post("/credit/topup", "amount=20").await, "/invoices/1", "one open request at a time");
    let other = kim.send("POST", "/credit/topup", "amount=50", None).await;
    assert!(other.status == StatusCode::BAD_REQUEST && other.body.contains("offene Aufladung \u{fc}ber einen anderen Betrag"), "{}", other.body);
    let page = kim.page("/invoices/1").await;
    assert!(page.contains("Guthabenaufladung RE-00001") && page.contains("20,00 €") && page.contains("keine Rechnung") && !page.contains("Umsatzsteuer 19"), "{page}");
    assert!(!page.contains("/invoices/1/xml"));
    assert_eq!(kim.status("GET", "/invoices/1/xml").await, StatusCode::NOT_FOUND);
    assert_eq!(kim.status("GET", "/invoices/1/pdf").await, StatusCode::OK);
    crate::billing::mark_paid(&app, 1, "bank", None).await.unwrap();
    assert!(kim.page("/dashboard").await.contains("Guthaben: 20,00 €"));
}

#[tokio::test]
async fn prepaid_only_offers_no_other_way_to_pay_for_services() {
    let app = crate::test_app().await;
    sqlx::query("INSERT INTO settings VALUES ('prepaid_only', '1'), ('topup_min', '5'), ('bank_details', 'IBAN DE00'), ('stripe_secret_key', 'sk_test'), ('stripe_webhook_secret', 'whsec_test')").execute(&app.db).await.unwrap();
    let mut kim = Browser::new(&app);
    kim.post("/register", "name=Kim&email=kim%40x.de&password=supersecret1").await;
    let invoice = crate::billing::manual_invoice(&app, 1, "Setup", 1500, "2026-01-01").await.unwrap();
    let page = kim.page(&format!("/invoices/{invoice}")).await;
    assert!(page.contains("wird aus Ihrem Guthaben bezahlt") && page.contains("Guthaben aufladen") && !page.contains("IBAN DE00") && !page.contains("/pay/stripe"), "{page}");
    assert_eq!(kim.status("POST", &format!("/invoices/{invoice}/pay/stripe")).await, StatusCode::NOT_FOUND);
    // The top-up is where the money comes in: it has the payment methods.
    let topup = kim.post("/credit/topup", "amount=20").await;
    let page = kim.page(&topup).await;
    assert!(page.contains("IBAN DE00") && page.contains("/pay/stripe") && !page.contains("wird aus Ihrem Guthaben bezahlt"), "{page}");
    // The documents say the same: bank details on the top-up, none on the invoice credit pays.
    const IBAN: &str = "<4942414E2044453030>";
    assert!(kim.send("GET", &format!("{topup}/pdf"), "", None).await.body.contains(IBAN));
    assert!(!kim.send("GET", &format!("/invoices/{invoice}/pdf"), "", None).await.body.contains(IBAN));
    let dashboard = kim.page("/dashboard").await;
    assert!(dashboard.contains("15,00 €") && !dashboard.contains("35,00 €"), "a top-up request is not a debt: {dashboard}");
    crate::billing::mark_paid(&app, 2, "bank", None).await.unwrap();
    let paid: String = sqlx::query_scalar("SELECT status FROM invoices WHERE id = ?").bind(invoice).fetch_one(&app.db).await.unwrap();
    assert_eq!(paid, "paid", "the fresh credit paid the open invoice");
    assert!(kim.page("/dashboard").await.contains("Guthaben: 5,00 €"));
}

#[tokio::test]
async fn top_ups_are_not_revenue_and_hold_no_account() {
    let app = crate::test_app().await;
    sqlx::query("INSERT INTO settings VALUES ('topup_min', '5')").execute(&app.db).await.unwrap();
    let mut kim = Browser::new(&app);
    kim.post("/register", "name=Kim&email=kim%40x.de&password=supersecret1").await;
    sqlx::query("UPDATE users SET is_admin = 1").execute(&app.db).await.unwrap();
    let mut lea = Browser::new(&app);
    lea.post("/register", "name=Lea&email=lea%40x.de&password=supersecret1").await;
    // Paid in 20, an invoice over 10 paid from it: the month shows 10, not 30.
    assert_eq!(lea.post("/credit/topup", "amount=20").await, "/invoices/1");
    crate::billing::mark_paid(&app, 1, "bank", None).await.unwrap();
    let bill = crate::billing::manual_invoice(&app, 2, "Setup", 1000, "2026-01-01").await.unwrap();
    crate::billing::pay_from_credit(&app, bill, Some(2)).await.unwrap();
    let report = kim.page("/admin/reports").await;
    assert!(report.contains("10,00 €") && !report.contains("30,00 €") && !report.contains("20,00 €"), "{report}");
    let month: String = sqlx::query_scalar("SELECT strftime('%Y-%m', 'now')").fetch_one(&app.db).await.unwrap();
    let csv = kim.page(&format!("/admin/reports/{month}.csv")).await;
    assert!(csv.contains(";\"\";\"Guthabenaufladung\"\r\n") && csv.contains("\"RE-00002\";"), "{csv}");
    // A top-up with the wrong amount can be taken back, by its owner only; then a new one is possible.
    let wrong = lea.post("/credit/topup", "amount=500").await;
    assert!(lea.page(&wrong).await.contains("Aufladung zurückziehen"));
    let mut other = Browser::new(&app);
    other.post("/register", "name=Oli&email=oli%40x.de&password=supersecret1").await;
    assert_eq!(other.send("POST", &format!("/credit/topup{}/withdraw", &wrong["/invoices".len()..]), "", None).await.status, StatusCode::NOT_FOUND);
    assert_eq!(lea.post(&format!("/credit/topup{}/withdraw", &wrong["/invoices".len()..]), "").await, "/dashboard");
    assert_ne!(lea.post("/credit/topup", "amount=50").await, wrong);
    assert_eq!(lea.send("POST", "/credit/topup/1/withdraw", "", None).await.status, StatusCode::NOT_FOUND, "a paid one stays");
    // Asking and withdrawing over and over ends after a few: each round sends mails.
    let mut loops = Browser::new(&app);
    loops.post("/register", "name=Lo&email=lo%40x.de&password=supersecret1").await;
    for _ in 0..5 {
        let asked = loops.post("/credit/topup", "amount=20").await;
        loops.post(&format!("/credit/topup{}/withdraw", &asked["/invoices".len()..]), "").await;
    }
    assert_eq!(loops.send("POST", "/credit/topup", "amount=20", None).await.status, StatusCode::BAD_REQUEST);
    // An unpaid top-up is cancelled when the account closes, instead of holding it open.
    let mut max = Browser::new(&app);
    max.post("/register", "name=Max&email=max%40x.de&password=supersecret1").await;
    let open = max.post("/credit/topup", "amount=20").await;
    // A closure that is refused (credit is left) leaves the top-up payable, and without the button that cannot work.
    sqlx::query("INSERT INTO credits (user_id, amount_cents, note) SELECT id, 5000, 'gift' FROM users WHERE email = 'max@x.de'").execute(&app.db).await.unwrap();
    max.send("POST", "/profile/close", "current=supersecret1", None).await;
    let status: String = sqlx::query_scalar("SELECT status FROM invoices WHERE '/invoices/' || id = ?").bind(&open).fetch_one(&app.db).await.unwrap();
    assert_eq!(status, "unpaid");
    assert!(!max.page(&open).await.contains("/credit\""), "no 'pay with credit' on a top-up");
    sqlx::query("DELETE FROM credits WHERE note = 'gift' AND amount_cents = 5000").execute(&app.db).await.unwrap();
    assert_eq!(max.post("/profile/close", "current=supersecret1").await, "/");
    let status: String = sqlx::query_scalar("SELECT status FROM invoices WHERE '/invoices/' || id = ?").bind(open).fetch_one(&app.db).await.unwrap();
    assert_eq!(status, "cancelled");
    // With mail set up, paying in needs a confirmed address, like ordering.
    sqlx::query("INSERT INTO settings VALUES ('smtp_url', 'smtp://localhost'), ('mail_from', 'a@b.c')").execute(&app.db).await.unwrap();
    let mut new = Browser::new(&app);
    new.post("/register", "name=Neu&email=neu%40x.de&password=supersecret1").await;
    assert_eq!(new.send("POST", "/credit/topup", "amount=20", None).await.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn addresses_are_bare_and_messages_have_a_limit() {
    let app = crate::test_app().await;
    let mut kim = Browser::new(&app);
    // The mail library would send these to kim@x.de, each spelling as a new account; @invalid is where closed accounts go.
    for wrong in ["a1%3Ckim%40x.de%3E", "Kim+%3Ckim%40x.de%3E", "closed-7%40invalid"] {
        kim.send("POST", "/register", &format!("name=Kim&email={wrong}&password=supersecret1"), None).await;
    }
    let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users").fetch_one(&app.db).await.unwrap();
    assert_eq!(users, 0);
    kim.post("/register", "name=Kim&email=kim%40x.de&password=supersecret1").await;
    assert!(kim.send("POST", "/profile/email", "email=b%3Clea%40x.de%3E&current=supersecret1", None).await.body.contains("gültige E-Mail-Adresse"));
    let pending: String = sqlx::query_scalar("SELECT pending_email FROM users").fetch_one(&app.db).await.unwrap();
    assert_eq!(pending, "");
    // 30 messages an hour, over all tickets; then the client waits.
    let ticket = kim.post("/tickets", "subject=Frage&body=Hallo").await;
    for _ in 0..29 {
        kim.post(&ticket, "body=noch+was").await;
    }
    assert_eq!(kim.send("POST", &ticket, "body=zu+viel", None).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(kim.send("POST", "/tickets", "subject=Neu&body=auch+zu+viel", None).await.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn an_address_change_needs_the_account_itself() {
    let app = crate::test_app().await;
    let mut kim = Browser::new(&app);
    kim.post("/register", "name=Kim&email=kim%40x.de&password=supersecret1").await;
    sqlx::query("INSERT INTO settings VALUES ('smtp_url', 'smtp://localhost'), ('mail_from', 'a@b.c')").execute(&app.db).await.unwrap();
    // Kim mistypes the new address; the link lands in a stranger's mailbox.
    kim.send("POST", "/profile/email", "email=kin%40x.de&current=supersecret1", None).await;
    let mail: String = sqlx::query_scalar("SELECT body FROM emails WHERE to_addr = 'kin@x.de'").fetch_one(&app.db).await.unwrap();
    let link = mail.split_whitespace().find(|word| word.contains("/verify/")).unwrap();
    let link = &link[link.find("/verify/").unwrap()..];
    let mut stranger = Browser::new(&app);
    assert_eq!(stranger.send("GET", link, "", None).await.status, StatusCode::BAD_REQUEST);
    let email: String = sqlx::query_scalar("SELECT email FROM users").fetch_one(&app.db).await.unwrap();
    assert_eq!(email, "kim@x.de", "the account stays where it is");
    // Kim, logged in, can use it.
    assert_eq!(kim.status("GET", link).await, StatusCode::SEE_OTHER);
    let email: String = sqlx::query_scalar("SELECT email FROM users").fetch_one(&app.db).await.unwrap();
    assert_eq!(email, "kin@x.de");
}

#[tokio::test]
async fn the_confirmation_mail_is_not_sent_over_and_over() {
    let app = crate::test_app().await;
    sqlx::query("INSERT INTO settings VALUES ('smtp_url', 'smtp://localhost'), ('mail_from', 'a@b.c')").execute(&app.db).await.unwrap();
    let mut kim = Browser::new(&app);
    kim.post("/register", "name=Kim&email=victim%40x.de&password=supersecret1").await;
    for _ in 0..5 {
        assert_eq!(kim.post("/verify", "").await, "/dashboard");
    }
    let mails: i64 = sqlx::query_scalar("SELECT count(*) FROM emails WHERE to_addr = 'victim@x.de'").fetch_one(&app.db).await.unwrap();
    assert_eq!(mails, 1, "the welcome mail, and no more within five minutes");
    // Later it works again.
    sqlx::query("UPDATE emails SET created_at = datetime('now', '-6 minutes')").execute(&app.db).await.unwrap();
    kim.post("/verify", "").await;
    let mails: i64 = sqlx::query_scalar("SELECT count(*) FROM emails WHERE to_addr = 'victim@x.de'").fetch_one(&app.db).await.unwrap();
    assert_eq!(mails, 2);
}

#[tokio::test]
async fn a_client_cannot_order_without_end() {
    let app = crate::test_app().await;
    let mut kim = Browser::new(&app);
    kim.post("/register", "name=Kim&email=kim%40x.de&password=supersecret1").await;
    sqlx::query("UPDATE users SET email_verified = 1").execute(&app.db).await.unwrap();
    sqlx::query("INSERT INTO products (name, price_cents, cycle, module) VALUES ('Web', 500, 'monthly', 'manual')").execute(&app.db).await.unwrap();
    for _ in 0..20 {
        assert!(kim.post("/order/1", "").await.starts_with("/invoices/"));
    }
    let refused = kim.send("POST", "/order/1", "", None).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "the twenty-first order of the day");
    let invoices: i64 = sqlx::query_scalar("SELECT count(*) FROM invoices").fetch_one(&app.db).await.unwrap();
    assert_eq!(invoices, 20);
}

#[tokio::test]
async fn a_reset_link_does_not_outlive_the_address_it_went_to() {
    let app = crate::test_app().await;
    let mut kim = Browser::new(&app);
    kim.post("/register", "name=Kim&email=old%40x.de&password=supersecret1").await;
    sqlx::query("INSERT INTO password_resets (token_hash, user_id, expires_at) VALUES ('h', 1, datetime('now', '+1 hour'))").execute(&app.db).await.unwrap();
    kim.send("POST", "/profile/email", "email=new%40x.de&current=supersecret1", None).await;
    let (email, links): (String, i64) = sqlx::query_as("SELECT email, (SELECT count(*) FROM password_resets) FROM users").fetch_one(&app.db).await.unwrap();
    assert_eq!((email.as_str(), links), ("new@x.de", 0));
}

#[tokio::test]
async fn an_invoice_in_a_debit_file_is_not_paid_another_way_as_well() {
    let app = crate::test_app().await;
    sqlx::query("INSERT INTO settings VALUES ('bank_details', 'IBAN DE00')").execute(&app.db).await.unwrap();
    let mut kim = Browser::new(&app);
    kim.post("/register", "name=Kim&email=kim%40x.de&password=supersecret1").await;
    let invoice = crate::billing::manual_invoice(&app, 1, "Setup", 1500, "2026-01-01").await.unwrap();
    sqlx::query("INSERT INTO credits (user_id, amount_cents, note) VALUES (1, 5000, 'gift')").execute(&app.db).await.unwrap();
    let page = format!("/invoices/{invoice}");
    assert!(kim.page(&page).await.contains("IBAN DE00"));
    // The file went to the bank; the client has no mandate (any more).
    sqlx::query("UPDATE invoices SET sepa_file_id = 3").execute(&app.db).await.unwrap();
    let shown = kim.page(&page).await;
    assert!(shown.contains("bereits per Lastschrift eingezogen") && !shown.contains("IBAN DE00") && !shown.contains(&format!("{page}/credit")), "{shown}");
    kim.send("POST", &format!("{page}/credit"), "", None).await;
    let status: String = sqlx::query_scalar("SELECT status FROM invoices").fetch_one(&app.db).await.unwrap();
    assert_eq!(status, "unpaid", "credit does not pay what the bank collects");
}
