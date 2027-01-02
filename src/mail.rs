//! Outgoing mail. Events queue rows in `emails`; a background task delivers them over SMTP.

use crate::settings::{self, Settings};
use crate::{i18n, App};
use minijinja::{context, Value};
use anyhow::Result;
use lettre::message::header::ContentType;
use lettre::message::{Attachment, Mailbox, MultiPart, SinglePart};
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use sqlx::SqliteExecutor;

pub const MAX_ATTEMPTS: i64 = 5;
/// The template value that names the invoice to attach.
const ATTACH: &str = "attach_invoice";

pub enum To<'a> {
    /// A client, by user id.
    User(i64),
    Addr(&'a str),
}

/// Renders `templates/mail/<lang>/<name>.txt` and queues the result. The template's first line is
/// the subject. Every template gets `site` and `base_url` on top of `ctx`. `lang` is the
/// recipient's language; a missing translation falls back to English.
pub async fn send(
    ex: impl SqliteExecutor<'_>,
    app: &App,
    s: &Settings,
    to: To<'_>,
    lang: &str,
    name: &str,
    ctx: Value,
) -> Result<()> {
    // A mail about an invoice names it here and gets it attached as a PDF when it is sent.
    let invoice: Option<i64> = ctx.get_attr(ATTACH).ok().and_then(|v| i64::try_from(v).ok());
    let ctx = context! { site => s["company_name"].as_str(), base_url => &*app.base_url, ..ctx };
    let template = app
        .template(s, &format!("mail/{lang}/{name}.txt"))
        .or_else(|_| app.template(s, &format!("mail/{}/{name}.txt", i18n::base(lang))))
        .or_else(|_| app.template(s, &format!("mail/{}/{name}.txt", i18n::SOURCE)))?;
    // A value the code forgot to hand over would be an empty spot in the mail, without any error.
    // In tests it is one; on a real server the mail still goes out.
    #[cfg(test)]
    for value in template.undeclared_variables(false) {
        assert!(!ctx.get_attr(&value)?.is_undefined(), "mail {name} ({lang}): nothing was handed over for `{value}`");
    }
    // The money and date filters format for the recipient, not for whoever triggered the mail.
    let text = i18n::sync_scope(lang.to_owned(), || template.render(ctx))?;
    let (subject, body) = text.split_once('\n').unwrap_or((&text, ""));
    match to {
        To::User(id) => queue_user(ex, id, subject.trim(), body.trim(), invoice).await,
        To::Addr(addr) => queue(ex, addr, subject.trim(), body.trim()).await,
    }
}

/// The language a client gets mails and invoice texts in.
pub async fn user_lang(ex: impl SqliteExecutor<'_>, user_id: i64) -> Result<String> {
    let lang: Option<String> = sqlx::query_scalar("SELECT lang FROM users WHERE id = ?").bind(user_id).fetch_optional(ex).await?;
    Ok(lang.filter(|l| !l.is_empty()).unwrap_or_else(i18n::default))
}

pub async fn queue(ex: impl SqliteExecutor<'_>, to: &str, subject: &str, body: &str) -> Result<()> {
    sqlx::query("INSERT INTO emails (to_addr, subject, body) VALUES (?, ?, ?)")
        .bind(to)
        .bind(subject)
        .bind(body)
        .execute(ex)
        .await?;
    Ok(())
}

async fn queue_user(ex: impl SqliteExecutor<'_>, user_id: i64, subject: &str, body: &str, invoice: Option<i64>) -> Result<()> {
    // A mail about an invoice goes to the client's address for invoices as well, if they named one.
    sqlx::query(
        "INSERT INTO emails (to_addr, subject, body, invoice_id)
         SELECT email, ?1, ?2, ?3 FROM users WHERE id = ?4 AND password_hash != '' -- a closed account has no address
         UNION ALL
         SELECT invoice_email, ?1, ?2, ?3 FROM users WHERE id = ?4 AND ?3 IS NOT NULL AND invoice_email NOT IN ('', email)",
    )
        .bind(subject)
        .bind(body)
        .bind(invoice)
        .bind(user_id)
        .execute(ex)
        .await?;
    Ok(())
}

/// The invoice a mail is about, as files in its client's language: the PDF and, for a company,
/// the e-invoice. A mail still goes out if they cannot be made.
pub async fn attachments(app: &App, s: &Settings, invoice: Option<i64>) -> Vec<(String, Vec<u8>, &'static str)> {
    let made = async {
        let Some(id) = invoice else { return Ok(vec![]) };
        let Some(invoice) = crate::web::client::invoice_any(app, s, id).await? else { return Ok(vec![]) };
        let lang = user_lang(&app.db, invoice.user_id).await?;
        let (name, pdf) = crate::pdf::invoice(app, s, &invoice, lang.clone()).await?;
        let mut files = vec![(name, pdf, "application/pdf")];
        let company: String = sqlx::query_scalar("SELECT company FROM users WHERE id = ?").bind(invoice.user_id).fetch_one(&app.db).await?;
        // A top-up is no invoice, so there is no e-invoice of it (or of its cancellation).
        if !company.is_empty() && !invoice.topup && let Ok((name, xml)) = crate::einvoice::xml(app, s, &invoice, lang).await? {
            files.push((name, xml.into_bytes(), "application/xml"));
        }
        anyhow::Ok(files)
    }
    .await;
    made.inspect_err(|e| eprintln!("invoice attachment: {e:#}")).unwrap_or_default()
}

/// Sends queued mails. Does nothing until SMTP is configured, so mails wait in the outbox.
pub async fn send_pending(app: &App) -> Result<()> {
    let s = settings::load(&app.db).await?;
    // Mails hold names, addresses and invoice texts: once sent they go after the days the admin
    // set. Mails still waiting stay, however old.
    let keep_days: i64 = s["mail_keep_days"].trim().parse().unwrap_or(0);
    if keep_days > 0 {
        sqlx::query("DELETE FROM emails WHERE sent_at < datetime('now', '-' || ? || ' days')").bind(keep_days).execute(&app.db).await?;
    }
    if s["smtp_url"].is_empty() || s["mail_from"].is_empty() {
        return Ok(());
    }
    let from: Mailbox = s["mail_from"].parse()?;
    let mailer = AsyncSmtpTransport::<Tokio1Executor>::from_url(&s["smtp_url"])?.build();
    // One statement picks the mails up and marks them as ours. A sender that died keeps its
    // mails for ten minutes, then the next one takes them.
    let mut pending: Vec<(i64, String, String, String, Option<i64>)> = sqlx::query_as(
        "UPDATE emails SET sending_since = datetime('now') WHERE id IN (
            SELECT id FROM emails WHERE sent_at IS NULL AND attempts < ?
              AND (sending_since IS NULL OR sending_since < datetime('now', '-10 minutes')) ORDER BY id LIMIT 50)
         RETURNING id, to_addr, subject, body, invoice_id",
    )
    .bind(MAX_ATTEMPTS)
    .fetch_all(&app.db)
    .await?;
    pending.sort();
    for (id, to, subject, body, invoice) in pending {
        let sent = async {
            let message = Message::builder().from(from.clone()).to(to.parse()?).subject(subject);
            let files = attachments(app, &s, invoice).await;
            let msg = if files.is_empty() {
                // Without the header some mail programs guess the character set and break umlauts.
                message.header(ContentType::TEXT_PLAIN).body(body)?
            } else {
                let mut parts = MultiPart::mixed().singlepart(SinglePart::plain(body));
                for (name, file, kind) in files {
                    parts = parts.singlepart(Attachment::new(name).body(file, ContentType::parse(kind)?));
                }
                message.multipart(parts)?
            };
            mailer.send(msg).await?;
            anyhow::Ok(())
        }
        .await;
        match sent {
            Ok(()) => sqlx::query("UPDATE emails SET sent_at = datetime('now'), last_error = NULL, sending_since = NULL WHERE id = ?").bind(id),
            Err(e) => sqlx::query("UPDATE emails SET attempts = attempts + 1, last_error = ?, sending_since = NULL WHERE id = ?")
                .bind(format!("{e:#}"))
                .bind(id),
        }
        .execute(&app.db)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sent_mails_go_after_the_days_the_admin_set() {
        let app = crate::test_app().await;
        let left = || async { sqlx::query_scalar::<_, String>("SELECT group_concat(subject) FROM (SELECT subject FROM emails ORDER BY id)").fetch_one(&app.db).await.unwrap() };
        sqlx::query(
            "INSERT INTO emails (to_addr, subject, body, sent_at) VALUES ('a@b.c', 'old', '', datetime('now', '-31 days')),
             ('a@b.c', 'recent', '', datetime('now', '-29 days')), ('a@b.c', 'waiting', '', NULL)",
        )
        .execute(&app.db)
        .await
        .unwrap();
        sqlx::query("UPDATE emails SET created_at = datetime('now', '-90 days')").execute(&app.db).await.unwrap();
        send_pending(&app).await.unwrap();
        assert_eq!(left().await, "old,recent,waiting", "nothing is deleted unless it is set");
        sqlx::query("INSERT INTO settings VALUES ('mail_keep_days', '30')").execute(&app.db).await.unwrap();
        send_pending(&app).await.unwrap();
        assert_eq!(left().await, "recent,waiting");
    }
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// A mail server that accepts everything and counts the mails. Returns its SMTP URL.
    async fn fake_smtp() -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("smtp://{}", listener.local_addr().unwrap());
        let received = Arc::new(AtomicUsize::new(0));
        let count = received.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let count = count.clone();
                tokio::spawn(async move {
                    let (read, mut write) = socket.into_split();
                    let mut lines = BufReader::new(read).lines();
                    write.write_all(b"220 test\r\n").await.unwrap();
                    let mut in_data = false;
                    while let Ok(Some(line)) = lines.next_line().await {
                        let reply: &[u8] = if in_data {
                            if line != "." {
                                continue;
                            }
                            in_data = false;
                            count.fetch_add(1, Ordering::SeqCst);
                            // Slow enough that the senders overlap.
                            tokio::time::sleep(std::time::Duration::from_millis(3)).await;
                            b"250 ok\r\n"
                        } else if line.starts_with("DATA") {
                            in_data = true;
                            b"354 go\r\n"
                        } else if line.starts_with("QUIT") {
                            b"221 bye\r\n"
                        } else {
                            b"250 ok\r\n"
                        };
                        if write.write_all(reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        (url, received)
    }

    #[tokio::test]
    async fn senders_at_the_same_moment_send_each_mail_once() {
        let app = crate::test_app().await;
        let (url, received) = fake_smtp().await;
        sqlx::query("INSERT INTO settings VALUES ('smtp_url', ?), ('mail_from', 'Shop <shop@example.com>')").bind(url).execute(&app.db).await.unwrap();
        for n in 0..12 {
            queue(&app.db, &format!("k{n}@example.com"), "Grüße", "Hallo").await.unwrap();
        }
        for sender in <[_; 3]>::from(tokio::join!(send_pending(&app), send_pending(&app), send_pending(&app))) {
            sender.unwrap();
        }
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM emails WHERE sent_at IS NULL OR sending_since IS NOT NULL").fetch_one(&app.db).await.unwrap();
        assert_eq!((received.load(Ordering::SeqCst), left), (12, 0));
    }
}
