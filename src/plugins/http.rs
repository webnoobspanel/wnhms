//! Provisioning modules that live outside this binary, in any language: we POST a signed JSON
//! request to a URL. Configured in the `http_modules` setting, one `name url secret` per line;
//! a product then uses the module key `http:<name>`. Protocol: docs/plugins.md.

use super::{Action, Provisioner, ServiceCtx};
use crate::settings::Settings;
use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use serde_json::Value;
use std::time::Duration;

pub struct Http;

/// Names of the configured modules, for the admin's product form.
pub fn names(settings: &Settings) -> impl Iterator<Item = &str> {
    settings["http_modules"].lines().filter_map(|l| l.split_whitespace().next())
}

fn lookup<'a>(settings: &'a Settings, name: &str) -> Option<(&'a str, &'a str)> {
    settings["http_modules"].lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        (parts.next()? == name).then_some(())?;
        Some((parts.next()?, parts.next()?))
    })
}

#[async_trait]
impl Provisioner for Http {
    fn key(&self) -> &str {
        "http"
    }

    async fn apply(&self, action: Action, ctx: &ServiceCtx, settings: &Settings) -> Result<Option<Value>> {
        let name = ctx.module.strip_prefix("http:").unwrap_or_default();
        let (url, secret) = lookup(settings, name)
            .ok_or_else(|| anyhow!("HTTP module '{name}' is not configured (needs: name url secret)"))?;
        let body = serde_json::to_vec(&serde_json::json!({ "action": action, "service": ctx }))?;
        // No redirects: they turn the POST into a GET without the action, and a 200 to that would count as done.
        let res = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?
            .post(url)
            .timeout(Duration::from_secs(120))
            .header("content-type", "application/json")
            .header(webnoobs_module::SIGNATURE_HEADER, super::sign(secret, webnoobs_module::unix_now(), &body))
            .body(body)
            .send()
            .await?;
        let status = res.status();
        let text = res.text().await?;
        if status == reqwest::StatusCode::BAD_REQUEST {
            return Err(anyhow::Error::new(webnoobs_module::ForClient(text.chars().take(500).collect())));
        }
        if !status.is_success() {
            bail!("{status}: {}", text.chars().take(500).collect::<String>());
        }
        // An empty body or one without "data" keeps the stored data.
        Ok(serde_json::from_str::<Value>(&text).ok().and_then(|v| v.get("data").cloned()).filter(|data| !data.is_null()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::billing;
    use axum::body::Bytes;
    use axum::http::{HeaderMap, StatusCode};

    #[test]
    fn finds_configured_module() {
        let mut s = Settings::new();
        s.insert("http_modules".into(), "panel https://panel.example/hook s3cret\n\nbroken-line\nvm http://10.0.0.2 x".into());
        assert_eq!(names(&s).collect::<Vec<_>>(), ["panel", "broken-line", "vm"]);
        assert_eq!(lookup(&s, "vm"), Some(("http://10.0.0.2", "x")));
        assert_eq!(lookup(&s, "broken-line"), None);
        assert_eq!(lookup(&s, "nope"), None);
    }

    /// A module as a third party would write it: verify the signature, act, return data.
    async fn fake_module(headers: HeaderMap, body: Bytes) -> (StatusCode, String) {
        let sig = headers.get(webnoobs_module::SIGNATURE_HEADER).and_then(|v| v.to_str().ok()).unwrap_or("");
        if !webnoobs_module::signature_ok("s3cret", sig, &body, webnoobs_module::unix_now()) {
            return (StatusCode::UNAUTHORIZED, "bad signature".into());
        }
        let req: webnoobs_module::Request = serde_json::from_slice(&body).unwrap();
        let mut data = serde_json::json!({ "Benutzer": format!("u{}", req.service.service_id), "Domain": req.service.label, "Plan": req.service.config["plan"] });
        if !req.service.config["options"].is_null() {
            data["Options"] = req.service.config["options"].clone();
        }
        if req.action == Action::Custom {
            if req.service.custom_input == "boom" {
                return (StatusCode::UNPROCESSABLE_ENTITY, "the module says no".into());
            }
            if req.service.custom_input == "taken" {
                return (StatusCode::BAD_REQUEST, "This name is taken.".into());
            }
            data = req.service.data.clone();
            if let Some(name) = req.service.custom_input.strip_prefix("slow-") {
                // Like "add a database": takes a moment and adds one thing to what is stored.
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                data[name] = true.into();
            }
            data["Last"] = format!("{}:{}", req.service.custom_action, req.service.custom_input).into();
        }
        (StatusCode::OK, serde_json::json!({ "data": data }).to_string())
    }

    #[tokio::test]
    async fn a_paid_plan_change_the_module_refused_is_tried_again() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, axum::Router::new().route("/hook", axum::routing::post(fake_module))).await.unwrap()
        });
        let app = crate::test_app().await;
        let set = |secret: &'static str| {
            let (db, value) = (app.db.clone(), format!("panel {url} {secret}"));
            async move {
                sqlx::query("INSERT OR REPLACE INTO settings VALUES ('http_modules', ?)").bind(value).execute(&db).await.unwrap();
            }
        };
        let product = || async { sqlx::query_scalar::<_, i64>("SELECT product_id FROM services WHERE id = 1").fetch_one(&app.db).await.unwrap() };
        sqlx::query("INSERT INTO users (email, name, password_hash) VALUES ('a@b.c', 'A', 'x')").execute(&app.db).await.unwrap();
        sqlx::query(
            "INSERT INTO products (name, price_cents, cycle, module, ask, config) VALUES
             ('Web', 500, 'monthly', 'http:panel', 'Domain', '{\"plan\":\"s\"}'), ('Web L', 1500, 'monthly', 'http:panel', 'Domain', '{\"plan\":\"l\"}')",
        )
        .execute(&app.db).await.unwrap();
        set("s3cret").await;
        let invoice = billing::order(&app, 1, 1, "example.org", "2026-01-01", "", &[]).await.unwrap();
        billing::mark_paid(&app, invoice, "bank", None).await.unwrap();

        // The module is unreachable for the core when the upgrade is paid: the service stays as it is.
        let upgrade = billing::change_plan(&app, 1, 2, "2026-01-10", None).await.unwrap().unwrap();
        set("wrong").await;
        billing::mark_paid(&app, upgrade, "bank", None).await.unwrap();
        assert_eq!(product().await, 1);
        billing::run(&app, "2026-01-10").await.unwrap();
        assert_eq!(product().await, 1, "still refused");
        let err = billing::change_plan(&app, 1, 2, "2026-01-10", None).await.unwrap_err();
        assert!(err.to_string().contains("still being set up"), "no second change (and invoice) while one waits: {err}");

        // Once it answers again, the next run applies what was paid for, once.
        set("s3cret").await;
        billing::run(&app, "2026-01-10").await.unwrap();
        assert_eq!(product().await, 2);
        let data: String = sqlx::query_scalar("SELECT data FROM services WHERE id = 1").fetch_one(&app.db).await.unwrap();
        assert!(data.contains(r#""Plan":"l""#), "{data}");
        let waiting: i64 = sqlx::query_scalar("SELECT count(*) FROM invoice_items WHERE upgrade_failed").fetch_one(&app.db).await.unwrap();
        assert_eq!(waiting, 0);
        // A later change back is not undone by the run.
        billing::change_plan(&app, 1, 1, "2026-01-11", None).await.unwrap();
        billing::run(&app, "2026-01-11").await.unwrap();
        assert_eq!(product().await, 1);

        // A paid order the module could not set up is served by the run, too.
        let status = || async { sqlx::query_scalar::<_, String>("SELECT status FROM services WHERE id = 2").fetch_one(&app.db).await.unwrap() };
        set("wrong").await;
        let invoice = billing::order(&app, 1, 1, "example.net", "2026-01-11", "", &[]).await.unwrap();
        billing::run(&app, "2026-01-11").await.unwrap();
        assert_eq!(status().await, "pending", "unpaid: the run leaves it alone");
        billing::mark_paid(&app, invoice, "bank", None).await.unwrap();
        billing::run(&app, "2026-01-11").await.unwrap();
        assert_eq!(status().await, "pending", "still refused");
        set("s3cret").await;
        billing::run(&app, "2026-01-11").await.unwrap();
        assert_eq!(status().await, "active");
    }

    #[tokio::test]
    async fn signed_call_reaches_the_module_and_its_data_is_stored() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, axum::Router::new().route("/hook", axum::routing::post(fake_module))).await.unwrap()
        });

        let app = crate::test_app().await;
        let set = |value: String| {
            let db = app.db.clone();
            async move {
                sqlx::query("INSERT OR REPLACE INTO settings VALUES ('http_modules', ?)").bind(value).execute(&db).await.unwrap();
            }
        };
        sqlx::query("INSERT INTO users (email, name, password_hash) VALUES ('a@b.c', 'A', 'x')")
            .execute(&app.db).await.unwrap();
        sqlx::query(
            "INSERT INTO products (name, price_cents, cycle, module, ask, config)
             VALUES ('Web', 500, 'monthly', 'http:panel', 'Domain', '{\"plan\":\"s\"}')",
        )
        .execute(&app.db).await.unwrap();
        let service = |id: i64| {
            let db = app.db.clone();
            async move {
                sqlx::query_as::<_, (String, String)>("SELECT status, data FROM services WHERE id = ?").bind(id).fetch_one(&db).await.unwrap()
            }
        };

        set(format!("panel {url} s3cret")).await;
        let invoice = billing::order(&app, 1, 1, "example.org", "2026-01-01", "", &[]).await.unwrap();
        billing::mark_paid(&app, invoice, "bank", None).await.unwrap();
        let (status, data) = service(1).await;
        assert_eq!(status, "active");
        assert_eq!(data, r#"{"Benutzer":"u1","Domain":"example.org","Plan":"s"}"#);

        // With the wrong secret the module refuses, the payment stands and the service waits for a retry.
        set(format!("panel {url} wrong")).await;
        sqlx::query("INSERT INTO settings VALUES ('admin_email', 'team@x.de')").execute(&app.db).await.unwrap();
        let invoice = billing::order(&app, 1, 1, "example.net", "2026-01-01", "", &[]).await.unwrap();
        billing::mark_paid(&app, invoice, "bank", None).await.unwrap();
        assert_eq!(service(2).await.0, "pending");
        let failure: String = sqlx::query_scalar("SELECT text FROM activity WHERE text LIKE 'Provisioning failed%'")
            .fetch_one(&app.db).await.unwrap();
        assert!(failure.contains("401") && failure.contains("bad signature"), "{failure}");
        let told: i64 = sqlx::query_scalar("SELECT count(*) FROM emails WHERE to_addr = 'team@x.de' AND subject LIKE '%service #2' AND body LIKE '%bad signature%/services/2'")
            .fetch_one(&app.db).await.unwrap();
        assert_eq!(told, 1, "the team is mailed: a client has paid and waits");

        set(format!("panel {url} s3cret")).await;
        billing::service_action(&app, 2, Action::Create, None).await.unwrap();
        assert_eq!(service(2).await.0, "active");

        // Booked options arrive in the module's configuration, next to the product's own.
        sqlx::query("INSERT INTO product_options (product_id, name, price_cents) VALUES (1, 'Backup', 200)").execute(&app.db).await.unwrap();
        let invoice = billing::order(&app, 1, 1, "example.com", "2026-01-01", "", &[1]).await.unwrap();
        billing::mark_paid(&app, invoice, "bank", None).await.unwrap();
        assert_eq!(service(3).await.1, r#"{"Benutzer":"u3","Domain":"example.com","Options":["Backup"],"Plan":"s"}"#);

        // A module's own action: name and input reach it, its answer is stored, nobody is mailed.
        let mails = || async { sqlx::query_scalar::<_, i64>("SELECT count(*) FROM emails").fetch_one(&app.db).await.unwrap() };
        let before = mails().await;
        billing::service_custom(&app, 1, "restart", "now", None).await.unwrap();
        assert!(service(1).await.1.contains(r#""Last":"restart:now""#));
        let err = billing::service_custom(&app, 1, "restart", "boom", None).await.unwrap_err();
        assert!(format!("{err:#}").contains("the module says no"));
        assert!(err.downcast_ref::<webnoobs_module::ForClient>().is_none(), "a 422 is for the team");
        // A 400 is the module speaking to the client, and only its sentence is passed on.
        let err = billing::service_custom(&app, 1, "restart", "taken", None).await.unwrap_err();
        assert_eq!(err.downcast_ref::<webnoobs_module::ForClient>().map(|m| m.0.as_str()), Some("This name is taken."));
        assert_eq!(mails().await, before);

        // Two actions on one service at the same moment (two clicks, two tabs): the second waits
        // for the first, so what the first one added is not wiped out by the second's answer.
        let (a, b) = tokio::join!(
            billing::service_custom(&app, 1, "restart", "slow-a", None),
            billing::service_custom(&app, 1, "restart", "slow-b", None)
        );
        (a.unwrap(), b.unwrap());
        let data = service(1).await.1;
        assert!(data.contains(r#""a":true"#) && data.contains(r#""b":true"#), "{data}");

        // A paid plan change the module refuses: the service stays on its plan and the team is mailed.
        sqlx::query("INSERT INTO products (name, price_cents, cycle, module, config) VALUES ('Web L', 900, 'monthly', 'http:panel', '{}')").execute(&app.db).await.unwrap();
        let upgrade = billing::change_plan(&app, 1, 2, "2026-01-10", None).await.unwrap().expect("a dearer plan is invoiced first");
        set(format!("panel {url} wrong")).await;
        billing::mark_paid(&app, upgrade, "bank", None).await.unwrap();
        let told: (i64, i64) = sqlx::query_as("SELECT (SELECT count(*) FROM emails WHERE to_addr = 'team@x.de' AND subject LIKE '%service #1'), (SELECT product_id FROM services WHERE id = 1)")
            .fetch_one(&app.db).await.unwrap();
        assert_eq!(told, (1, 1));
    }
}
