//! The outgoing webhook: tells one URL of the admin's choice what happened (invoice paid, service
//! suspended, ...), so other systems can react without a plugin. The events themselves are written
//! by database triggers (migration 0021).

use crate::{settings, App};
use anyhow::Result;
use std::time::Duration;

/// After this many failed deliveries an event is given up.
pub const MAX_TRIES: i64 = 12;

/// Sends the waiting events, oldest first, and stops at the first failure so the receiver sees
/// them in order. A failed event is tried again later, with growing pauses (about 10 hours in all).
pub async fn deliver(app: &App) -> Result<()> {
    let s = settings::load(&app.db).await?;
    if s["hook_url"].is_empty() {
        // Nobody listens: do not let the table grow.
        sqlx::query("DELETE FROM events").execute(&app.db).await?;
        return Ok(());
    }
    sqlx::query("DELETE FROM events WHERE created_at < datetime('now', '-30 days')").execute(&app.db).await?;
    let waiting: Vec<(i64, String, String, String, bool)> = sqlx::query_as(
        "SELECT id, event, data, created_at, next_try <= datetime('now') FROM events WHERE sent_at IS NULL AND tries < ? ORDER BY id LIMIT 100",
    )
    .bind(MAX_TRIES)
    .fetch_all(&app.db)
    .await?;
    let http = reqwest::Client::builder()
        // A redirect turns the POST into a GET without the event; a 200 to that would count as delivered.
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()?;
    for (id, event, data, created_at, due) in waiting {
        // An event that failed and is not due yet holds back the ones behind it.
        if !due {
            break;
        }
        let data = payload(&data);
        let body = serde_json::json!({ "id": id, "event": event, "created_at": created_at, "data": data }).to_string();
        let sent = http
            .post(&s["hook_url"])
            .header("Content-Type", "application/json")
            .header("X-Webnoobs-Signature", webnoobs_module::sign(&s["hook_secret"], webnoobs_module::unix_now(), body.as_bytes()))
            .body(body)
            .send()
            .await;
        if sent.is_ok_and(|res| res.status().is_success()) {
            sqlx::query("UPDATE events SET sent_at = datetime('now') WHERE id = ?").bind(id).execute(&app.db).await?;
        } else {
            sqlx::query("UPDATE events SET tries = tries + 1, next_try = datetime('now', '+' || ((tries + 1) * (tries + 1)) || ' minutes') WHERE id = ?")
                .bind(id)
                .execute(&app.db)
                .await?;
            break;
        }
    }
    Ok(())
}

/// An event's stored data as JSON. Data that is no JSON goes out as plain text: failing here
/// would stop this event and every one behind it for good, without even counting as a try.
fn payload(data: &str) -> serde_json::Value {
    serde_json::from_str(data).unwrap_or_else(|_| data.into())
}

#[test]
fn broken_event_data_is_sent_as_text_instead_of_blocking_the_queue() {
    assert_eq!(payload(r#"{"invoice_id":7}"#), serde_json::json!({ "invoice_id": 7 }));
    assert_eq!(payload("not json"), serde_json::json!("not json"));
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, StatusCode};
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn closing_and_reopening_a_ticket_are_events() {
        let app = crate::test_app().await;
        sqlx::query("INSERT INTO users (email, name, password_hash) VALUES ('a@b.c', 'A', 'x')").execute(&app.db).await.unwrap();
        sqlx::query("INSERT INTO tickets (user_id, subject) VALUES (1, 'Help')").execute(&app.db).await.unwrap();
        // Every message sets whose turn it is; that alone is no event of its own.
        for status in ["answered", "open", "closed", "closed", "answered"] {
            sqlx::query("UPDATE tickets SET status = ?").bind(status).execute(&app.db).await.unwrap();
        }
        let events: Vec<(String, String)> = sqlx::query_as("SELECT event, data FROM events WHERE event LIKE 'ticket.%' ORDER BY id").fetch_all(&app.db).await.unwrap();
        let names: Vec<&str> = events.iter().map(|(event, _)| event.as_str()).collect();
        assert_eq!(names, ["ticket.created", "ticket.closed", "ticket.reopened"]);
        assert_eq!(events[1].1, r#"{"ticket_id":1,"client_id":1}"#);
    }

    #[tokio::test]
    async fn events_reach_the_hook_signed_and_in_order() {
        let got: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let (seen, fail) = (got.clone(), Arc::new(Mutex::new(false)));
        let failing = fail.clone();
        let receiver = axum::Router::new().route("/hook", axum::routing::post(move |headers: HeaderMap, body: String| async move {
            if *failing.lock().unwrap() {
                return StatusCode::INTERNAL_SERVER_ERROR;
            }
            seen.lock().unwrap().push((headers["x-webnoobs-signature"].to_str().unwrap().to_owned(), body));
            StatusCode::OK
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, receiver).await.unwrap() });

        let app = crate::test_app().await;
        let count = || async { sqlx::query_scalar::<_, i64>("SELECT count(*) FROM events WHERE sent_at IS NULL").fetch_one(&app.db).await.unwrap() };
        sqlx::query("INSERT INTO users (email, name, password_hash) VALUES ('a@b.c', 'A', 'x')").execute(&app.db).await.unwrap();
        // Without a hook nothing piles up.
        super::deliver(&app).await.unwrap();
        assert_eq!(count().await, 0);

        sqlx::query("INSERT INTO settings VALUES ('hook_url', ?), ('hook_secret', 's3cret')").bind(&url).execute(&app.db).await.unwrap();
        let invoice = crate::billing::manual_invoice(&app, 1, "Setup", 1500, "2026-01-01").await.unwrap();
        crate::billing::mark_paid(&app, invoice, "bank", None).await.unwrap();
        *fail.lock().unwrap() = true;
        super::deliver(&app).await.unwrap();
        assert_eq!((count().await, got.lock().unwrap().len()), (2, 0), "a failed delivery keeps the events");
        *fail.lock().unwrap() = false;
        super::deliver(&app).await.unwrap();
        assert_eq!(got.lock().unwrap().len(), 0, "and waits before the next try");
        sqlx::query("UPDATE events SET next_try = datetime('now')").execute(&app.db).await.unwrap();
        super::deliver(&app).await.unwrap();

        let got = got.lock().unwrap().clone(); // a copy, so the lock is not held across the await below
        let events: Vec<serde_json::Value> = got.iter().map(|(_, body)| serde_json::from_str(body).unwrap()).collect();
        assert_eq!(events.iter().map(|e| e["event"].as_str().unwrap()).collect::<Vec<_>>(), ["invoice.created", "invoice.paid"]);
        assert_eq!(events[1]["data"], serde_json::json!({ "invoice_id": invoice, "client_id": 1, "status": "paid" }));
        for (signature, body) in got.iter() {
            assert!(webnoobs_module::signature_ok("s3cret", signature, body.as_bytes(), webnoobs_module::unix_now()));
            assert!(!webnoobs_module::signature_ok("wrong", signature, body.as_bytes(), webnoobs_module::unix_now()));
        }
        assert_eq!(count().await, 0);
    }

    #[tokio::test]
    async fn cancelling_a_plan_change_and_closing_an_account_are_events() {
        let app = crate::test_app().await;
        sqlx::query("INSERT INTO users (email, name, password_hash) VALUES ('a@b.c', 'A', 'x')").execute(&app.db).await.unwrap();
        sqlx::query("INSERT INTO products (name, price_cents, cycle, module) VALUES ('S', 500, 'monthly', 'manual'), ('L', 900, 'monthly', 'manual')").execute(&app.db).await.unwrap();
        sqlx::query("INSERT INTO services (user_id, product_id, price_cents) VALUES (1, 1, 500)").execute(&app.db).await.unwrap();
        sqlx::query("DELETE FROM events").execute(&app.db).await.unwrap();
        // Writing the same value again is no news.
        for change in [
            "UPDATE services SET cancel_at_period_end = 1", "UPDATE services SET cancel_at_period_end = 1", "UPDATE services SET cancel_at_period_end = 0",
            "UPDATE services SET product_id = 2, price_cents = 900", "UPDATE services SET product_id = 2",
            "UPDATE users SET password_hash = 'y'", "UPDATE users SET password_hash = ''", "UPDATE users SET password_hash = ''",
        ] {
            sqlx::query(sqlx::AssertSqlSafe(change)).execute(&app.db).await.unwrap();
        }
        let events: Vec<(String, String)> = sqlx::query_as("SELECT event, data FROM events ORDER BY id").fetch_all(&app.db).await.unwrap();
        let names: Vec<&str> = events.iter().map(|(event, _)| event.as_str()).collect();
        assert_eq!(names, ["service.cancel_requested", "service.cancel_withdrawn", "service.plan_changed", "client.closed"]);
        assert_eq!(events[2].1, r#"{"service_id":1,"client_id":1,"product_id":2,"status":"pending"}"#);
    }

    #[tokio::test]
    async fn a_changed_name_or_address_is_an_event_once() {
        let app = crate::test_app().await;
        sqlx::query("INSERT INTO users (email, name, password_hash) VALUES ('a@b.c', 'A', 'x')").execute(&app.db).await.unwrap();
        sqlx::query("DELETE FROM events").execute(&app.db).await.unwrap();
        // The same values again, a login detail and closing the account are not this event.
        for change in [
            "UPDATE users SET name = 'A', address = ''", "UPDATE users SET name = 'B', address = 'Weg 1'", "UPDATE users SET totp_last_step = 5, notes = 'n'",
            "UPDATE users SET email = 'closed@invalid', name = '#1', address = '', password_hash = ''",
        ] {
            sqlx::query(sqlx::AssertSqlSafe(change)).execute(&app.db).await.unwrap();
        }
        let events: Vec<(String, String)> = sqlx::query_as("SELECT event, data FROM events ORDER BY id").fetch_all(&app.db).await.unwrap();
        assert_eq!(events, [("client.updated".to_string(), r#"{"client_id":1}"#.to_string()), ("client.closed".to_string(), r#"{"client_id":1}"#.to_string())]);
    }

    #[tokio::test]
    async fn every_credit_entry_is_an_event() {
        let app = crate::test_app().await;
        sqlx::query("INSERT INTO users (email, name, password_hash) VALUES ('a@b.c', 'A', 'x')").execute(&app.db).await.unwrap();
        sqlx::query("INSERT INTO credits (user_id, amount_cents, note) VALUES (1, 2500, 'gift'), (1, -700, 'spent')").execute(&app.db).await.unwrap();
        let data: Vec<String> = sqlx::query_scalar("SELECT data FROM events WHERE event = 'credit.booked' ORDER BY id").fetch_all(&app.db).await.unwrap();
        assert_eq!(data, [r#"{"credit_id":1,"client_id":1,"amount_cents":2500,"invoice_id":null}"#, r#"{"credit_id":2,"client_id":1,"amount_cents":-700,"invoice_id":null}"#]);
    }
}
