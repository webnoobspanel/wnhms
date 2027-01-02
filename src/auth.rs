//! Passwords (argon2), cookie sessions, login throttling, password reset and the `User` / `Admin` extractors.

use crate::{mail, random_token, sha256_hex, web::Error, App};
use anyhow::{anyhow, Result};
use argon2::password_hash::{phc::PasswordHash, PasswordHasher, PasswordVerifier};
use argon2::Argon2;
use axum::extract::FromRequestParts;
use axum::http::{header::COOKIE, request::Parts, HeaderMap};

const COOKIE_NAME: &str = "sid";
const SESSION_DAYS: i64 = 30;
pub const MIN_PASSWORD_CHARS: usize = 10;
const MAX_FAILURES: i64 = 10;
const FAILURE_WINDOW: &str = "-15 minutes";

#[derive(Clone, serde::Serialize, sqlx::FromRow)]
pub struct User {
    pub id: i64,
    pub email: String,
    pub name: String,
    pub is_admin: bool,
    pub is_support: bool,
    /// The address was never confirmed through its link. False where a query leaves the column out.
    #[sqlx(default)]
    pub unconfirmed: bool,
}

pub struct Admin(pub User);
/// An admin or a member of the support staff.
pub struct Staff(pub User);

pub fn hash_password(password: &str) -> Result<String> {
    Ok(Argon2::default()
        .hash_password(password.as_bytes())
        .map_err(|e| anyhow!("hashing failed: {e}"))?
        .to_string())
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    PasswordHash::new(hash)
        .is_ok_and(|h| Argon2::default().verify_password(password.as_bytes(), &h).is_ok())
}

fn session_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(COOKIE_NAME)?.strip_prefix('='))
}

fn cookie(app: &App, token: &str, max_age_secs: i64) -> String {
    let secure = if app.base_url.starts_with("https://") { "; Secure" } else { "" };
    // SameSite=Lax keeps the cookie off cross-site POSTs; web::guard checks Origin on top.
    format!("{COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age_secs}{secure}")
}

/// Starts a session and returns the Set-Cookie value. Only the token's hash is stored.
pub async fn login(app: &App, user_id: i64) -> Result<String> {
    session(app, user_id, SESSION_DAYS * 86400).await
}

/// An admin looks at the system as this client: a session of one hour, in place of the admin's own.
pub async fn login_as(app: &App, admin: &HeaderMap, client_id: i64) -> Result<String> {
    logout(app, admin).await?;
    session(app, client_id, 3600).await
}

async fn session(app: &App, user_id: i64, seconds: i64) -> Result<String> {
    let token = random_token()?;
    sqlx::query("INSERT INTO sessions (token, user_id, expires_at) VALUES (?, ?, datetime('now', ?))")
        .bind(sha256_hex(&token))
        .bind(user_id)
        .bind(format!("+{seconds} seconds"))
        .execute(&app.db)
        .await?;
    sqlx::query("DELETE FROM sessions WHERE expires_at < datetime('now')").execute(&app.db).await?;
    Ok(cookie(app, &token, seconds))
}

/// Ends the session and returns the Set-Cookie value that clears the cookie.
pub async fn logout(app: &App, headers: &HeaderMap) -> Result<String> {
    if let Some(token) = session_token(headers) {
        sqlx::query("DELETE FROM sessions WHERE token = ?").bind(sha256_hex(token)).execute(&app.db).await?;
    }
    Ok(cookie(app, "", 0))
}

pub async fn current_user(app: &App, headers: &HeaderMap) -> Result<Option<User>> {
    let Some(token) = session_token(headers) else { return Ok(None) };
    Ok(sqlx::query_as(
        "SELECT u.id, u.email, u.name, u.is_admin, u.is_support, NOT u.email_verified AS unconfirmed
         FROM sessions s JOIN users u ON u.id = s.user_id
         WHERE s.token = ? AND s.expires_at > datetime('now')",
    )
    .bind(sha256_hex(token))
    .fetch_optional(&app.db)
    .await?)
}

pub enum Login {
    Ok(i64),
    Wrong,
    /// The password is right; the account also wants a code from the authenticator app.
    NeedCode,
    /// Too many failures for this email recently.
    Throttled,
}

/// The profile asks for the current password before it changes something that matters. `None`
/// if `password` is right; else what to tell the user. Wrong ones count like failed logins: a
/// session left open on a shared computer must not be a place to guess the password without limit.
pub async fn wrong_password(app: &App, user_id: i64, password: &str, hash: &str) -> Result<Option<String>> {
    let counted = sqlx::query(
        "INSERT INTO login_failures (email) SELECT email FROM users WHERE id = ?1
           AND (SELECT count(*) FROM login_failures WHERE email = users.email AND at > datetime('now', ?2)) < ?3",
    )
    .bind(user_id)
    .bind(FAILURE_WINDOW)
    .bind(MAX_FAILURES)
    .execute(&app.db)
    .await?;
    if counted.rows_affected() == 0 {
        return Ok(Some(crate::i18n::tr("Too many failed attempts. Please try again in 15 minutes.")));
    }
    if !verify_password(password, hash) {
        return Ok(Some(crate::i18n::tr("The current password is wrong.")));
    }
    // Right: the attempt counted above is taken back.
    sqlx::query("DELETE FROM login_failures WHERE rowid = ?").bind(counted.last_insert_rowid()).execute(&app.db).await?;
    Ok(None)
}

/// Checks email, password and, for accounts with two-factor login, the authenticator code.
/// Failures are counted per email to slow down guessing.
// shortcut: throttling is per email only, so an attacker can lock a known address out for 15 minutes
// at a time; add per-IP limits at the reverse proxy.
pub async fn check_login(app: &App, email: &str, password: &str, code: &str) -> Result<Login> {
    // No address is longer than 254 characters. Failed attempts are stored under what was typed,
    // so without this anyone could fill the database with megabytes per request.
    if email.len() > 254 {
        return Ok(Login::Wrong);
    }
    // The attempt is counted as a failure before the password is looked at, in one statement with
    // the limit: attempts sent side by side would otherwise all pass a count made beforehand.
    let counted = sqlx::query(
        "INSERT INTO login_failures (email) SELECT ?1 WHERE (SELECT count(*) FROM login_failures WHERE email = ?1 AND at > datetime('now', ?2)) < ?3",
    )
    .bind(email)
    .bind(FAILURE_WINDOW)
    .bind(MAX_FAILURES)
    .execute(&app.db)
    .await?;
    if counted.rows_affected() == 0 {
        return Ok(Login::Throttled);
    }
    let found: Option<(i64, String, String, i64)> =
        sqlx::query_as("SELECT id, password_hash, totp_secret, totp_last_step FROM users WHERE email = ?")
            .bind(email)
            .fetch_optional(&app.db)
            .await?;
    let password_ok = found.as_ref().is_some_and(|(_, hash, ..)| verify_password(password, hash));
    match found {
        Some((_, _, secret, _)) if password_ok && !secret.is_empty() && code.trim().is_empty() => {
            // Right password, the code is asked for next: that was no failure.
            sqlx::query("DELETE FROM login_failures WHERE rowid = ?").bind(counted.last_insert_rowid()).execute(&app.db).await?;
            Ok(Login::NeedCode)
        }
        Some((id, _, secret, last_step)) if password_ok => {
            if !secret.is_empty() {
                let Some(step) = crate::totp::verify(&secret, code, now_unix()?, last_step as u64) else {
                    // Wrong codes count like wrong passwords, or the six digits could be guessed.
                    return Ok(Login::NeedCode);
                };
                // Only if nobody has used this step meanwhile: the same code sent twice at the
                // same moment would otherwise pass both times (both read the old step above).
                let used = sqlx::query("UPDATE users SET totp_last_step = ?1 WHERE id = ?2 AND totp_last_step < ?1")
                    .bind(step as i64)
                    .bind(id)
                    .execute(&app.db)
                    .await?;
                if used.rows_affected() == 0 {
                    return Ok(Login::NeedCode);
                }
            }
            sqlx::query("DELETE FROM login_failures WHERE email = ?").bind(email).execute(&app.db).await?;
            Ok(Login::Ok(id))
        }
        _ => {
            sqlx::query("DELETE FROM login_failures WHERE at < datetime('now', '-1 day')").execute(&app.db).await?;
            Ok(Login::Wrong)
        }
    }
}

/// Mails the account a link that confirms its email address (also the welcome mail).
pub async fn send_verification(app: &App, user_id: i64) -> Result<()> {
    let token = random_token()?;
    let s = crate::settings::load(&app.db).await?;
    let mut tx = app.tx().await?;
    // This link goes to the current address, so it must not confirm a requested new one: whoever
    // asks for it again while a change is waiting gives the change up.
    let name: String = sqlx::query_scalar("UPDATE users SET verify_hash = ?, pending_email = '' WHERE id = ? RETURNING name")
        .bind(sha256_hex(&token))
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await?;
    let lang = mail::user_lang(&mut *tx, user_id).await?;
    mail::send(&mut *tx, app, &s, mail::To::User(user_id), &lang, "welcome", minijinja::context! { name, token }).await?;
    tx.commit().await?;
    Ok(())
}

/// Confirms the address the link was mailed to; a requested new address takes effect with it.
/// False for an unknown or used link, or if someone else registered the new address meanwhile.
/// `session` is who is logged in. Confirming the address of a new account needs nobody; moving
/// an account to another address needs the account itself: the link went to the new address,
/// and if that was mistyped, its mailbox belongs to a stranger who would take the account with it.
pub async fn verify_email(app: &App, token: &str, session: Option<i64>) -> Result<bool> {
    let done: Result<Option<i64>, sqlx::Error> = sqlx::query_scalar(
        "UPDATE users SET email = CASE WHEN pending_email != '' THEN pending_email ELSE email END,
                pending_email = '', email_verified = 1, verify_hash = ''
         WHERE verify_hash = ?1 AND (pending_email = '' OR id = ?2) RETURNING id",
    )
    .bind(sha256_hex(token))
    .bind(session)
    .fetch_optional(&app.db)
    .await;
    match done {
        Ok(Some(user_id)) => {
            // A reset link mailed to the address the account just left stops working with it.
            sqlx::query("DELETE FROM password_resets WHERE user_id = ?").bind(user_id).execute(&app.db).await?;
            Ok(true)
        }
        Ok(None) => Ok(false),
        Err(e) if e.as_database_error().is_some_and(|d| d.is_unique_violation()) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub enum EmailChange {
    /// Mail delivery is off, so the address was changed right away.
    Done,
    /// A link went to the new address.
    Mailed,
    Taken,
    /// A link went out less than five minutes ago.
    TooSoon,
}

/// Starts changing a user's email address: the new one has to prove itself through a mailed link.
pub async fn change_email(app: &App, user: &User, new: &str) -> Result<EmailChange> {
    let taken: Option<i64> = sqlx::query_scalar("SELECT id FROM users WHERE email = ?").bind(new).fetch_optional(&app.db).await?;
    if taken.is_some() {
        return Ok(EmailChange::Taken);
    }
    let s = crate::settings::load(&app.db).await?;
    if s["smtp_url"].is_empty() || s["mail_from"].is_empty() {
        // Links mailed before go with it: one for a change asked for while mail was still on must
        // not move the address later, and the welcome link to the old address proves nothing about the new.
        sqlx::query("UPDATE users SET email = ?, verify_hash = '', pending_email = '' WHERE id = ?").bind(new).bind(user.id).execute(&app.db).await?;
        sqlx::query("DELETE FROM password_resets WHERE user_id = ?").bind(user.id).execute(&app.db).await?;
        return Ok(EmailChange::Done);
    }
    // One at a time: requests sent at the same moment would all pass the check below before one of them has written.
    let _one_at_a_time = crate::billing::client_lock(user.id).await;
    // One link per five minutes: the link goes to an address the client just typed in, so without
    // a limit an account could be used to send mail to anybody, as often as wanted.
    if sqlx::query_scalar("SELECT email_change_at > datetime('now', '-5 minutes') FROM users WHERE id = ?").bind(user.id).fetch_one(&app.db).await? {
        return Ok(EmailChange::TooSoon);
    }
    let token = random_token()?;
    let mut tx = app.tx().await?;
    sqlx::query("UPDATE users SET pending_email = ?, verify_hash = ?, email_change_at = datetime('now') WHERE id = ?")
        .bind(new)
        .bind(sha256_hex(&token))
        .bind(user.id)
        .execute(&mut *tx)
        .await?;
    let lang = mail::user_lang(&mut *tx, user.id).await?;
    let ctx = minijinja::context! { name => user.name.as_str(), token };
    mail::send(&mut *tx, app, &s, mail::To::Addr(new), &lang, "email_change", ctx).await?;
    // The old address hears about it too: whoever took over the account cannot move it away unnoticed.
    let ctx = minijinja::context! { name => user.name.as_str(), new };
    mail::send(&mut *tx, app, &s, mail::To::Addr(&user.email), &lang, "email_change_notice", ctx).await?;
    tx.commit().await?;
    Ok(EmailChange::Mailed)
}

/// Deletes the payment method saved at the gateway. A gateway that is switched off cannot be
/// asked: the client's wish (or the closure of their account) still goes through, and the team is
/// told to delete that customer at the gateway by hand.
pub async fn forget_payment_method(app: &App, s: &crate::settings::Settings, key: &str, customer: &str) -> Result<()> {
    let Some(gateway) = app.plugins.gateway(key).filter(|_| !customer.is_empty()) else { return Ok(()) };
    if gateway.enabled(s) {
        return gateway.forget(s, customer).await;
    }
    crate::log(&app.db, None, &crate::logf("The saved payment method {} at {} could not be deleted there, the gateway is switched off: delete it at the gateway by hand", &[customer, key])).await?;
    Ok(())
}

/// Closes a client's account for good and removes the personal data in it: profile, logins,
/// tickets, mails, service logins. Invoices stay, with the names and addresses printed on them,
/// because the law makes the seller keep them; so do direct debit mandates. `Ok(false)`: not
/// possible yet, something is still running, unpaid or owed (or it is a team account).
pub async fn close_account(app: &App, user_id: i64) -> Result<bool> {
    let s = crate::settings::load(&app.db).await?;
    // A top-up nobody paid is only an offer to pay in: it goes, instead of holding the account.
    // Not one a direct debit is collecting.
    let topups: Vec<i64> = sqlx::query_scalar("SELECT id FROM invoices WHERE user_id = ? AND status = 'unpaid' AND topup AND coalesce(sepa_file_id, 0) = 0")
        .bind(user_id)
        .fetch_all(&app.db)
        .await?;
    const BLOCKED: &str = "SELECT is_admin OR is_support
           OR EXISTS (SELECT 1 FROM services WHERE user_id = u.id AND status IN ('pending', 'active', 'suspended'))
           OR EXISTS (SELECT 1 FROM invoices WHERE user_id = u.id AND status = 'unpaid' AND NOT (topup AND coalesce(sepa_file_id, 0) = 0))
           OR (SELECT coalesce(sum(amount_cents), 0) FROM credits WHERE user_id = u.id) != 0
         FROM users u WHERE id = ?";
    if sqlx::query_scalar(BLOCKED).bind(user_id).fetch_one(&app.db).await? {
        return Ok(false);
    }
    let (key, customer): (String, String) = sqlx::query_as("SELECT pay_gateway, pay_customer FROM users WHERE id = ?").bind(user_id).fetch_one(&app.db).await?;
    // The payment provider not answering is said, not an "internal error"; nothing is changed yet.
    if let Err(e) = forget_payment_method(app, &s, &key, &customer).await {
        crate::log(&app.db, Some(user_id), &crate::logf("Closing the account: the saved payment method could not be removed: {}", &[&format!("{e:#}")])).await?;
        return Err(webnoobs_module::ForClient(crate::i18n::tr("The saved payment method could not be removed just now, so the account was not closed. Please try again later.")).into());
    }
    // Only now that the account really goes: a refused closure must leave the top-up payable.
    for id in topups {
        crate::billing::cancel_invoice(app, id, None).await?;
    }
    // It is gone there whether or not the closure goes through below: no charge is tried on it.
    sqlx::query("UPDATE users SET pay_gateway = '', pay_customer = '' WHERE id = ?").bind(user_id).execute(&app.db).await?;
    let mut tx = app.tx().await?;
    // Once more, now that nothing else can write: an order placed in another window while the
    // lines above ran must not end in a closed account with a service on it.
    if sqlx::query_scalar(BLOCKED).bind(user_id).fetch_one(&mut *tx).await? {
        return Ok(false);
    }
    for sql in [
        // At the second address only this client's invoice mails: a bookkeeper may get those of other clients too.
        "DELETE FROM emails WHERE to_addr = (SELECT email FROM users WHERE id = ?1)
            OR (to_addr = (SELECT invoice_email FROM users WHERE id = ?1) AND invoice_id IN (SELECT id FROM invoices WHERE user_id = ?1))",
        "DELETE FROM login_failures WHERE email = (SELECT email FROM users WHERE id = ?1)",
        "DELETE FROM sessions WHERE user_id = ?1",
        "DELETE FROM password_resets WHERE user_id = ?1",
        "DELETE FROM api_tokens WHERE user_id = ?1",
        "DELETE FROM cart WHERE user_id = ?1",
        "DELETE FROM ticket_messages WHERE ticket_id IN (SELECT id FROM tickets WHERE user_id = ?1)",
        "DELETE FROM tickets WHERE user_id = ?1",
        "UPDATE services SET data = '{}' WHERE user_id = ?1",
        "UPDATE mandates SET revoked_at = coalesce(revoked_at, datetime('now')) WHERE user_id = ?1",
        // An empty password hash matches no password; the address frees the real one for a new account.
        "UPDATE users SET email = 'closed-' || id || '@invalid', name = '#' || id, password_hash = '', company = '', address = '',
                vat_id = '', buyer_reference = '', country = '', invoice_email = '', reverse_charge = 0, notes = '', totp_secret = '', totp_pending = '', verify_hash = '', pending_email = '',
                pay_gateway = '', pay_customer = '' WHERE id = ?1",
    ] {
        sqlx::query(sql).bind(user_id).execute(&mut *tx).await?;
    }
    crate::log(&mut *tx, None, &crate::logf("Account #{} closed, personal data removed", &[&user_id.to_string()])).await?;
    tx.commit().await?;
    Ok(true)
}

/// Whether the user still has to confirm their address before ordering. Without mail delivery
/// nobody could, so then nobody has to.
pub async fn must_verify(app: &App, user: &User) -> Result<bool> {
    let s = crate::settings::load(&app.db).await?;
    if user.is_admin || s["smtp_url"].is_empty() || s["mail_from"].is_empty() {
        return Ok(false);
    }
    let verified: bool = sqlx::query_scalar("SELECT email_verified FROM users WHERE id = ?").bind(user.id).fetch_one(&app.db).await?;
    Ok(!verified)
}

pub fn now_unix() -> Result<u64> {
    Ok(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs())
}

/// Mails a reset link if the address has an account. Callers show the same answer either way.
pub async fn request_reset(app: &App, email: &str) -> Result<()> {
    // Not a closed account: nobody reads its address, and it has no password to set.
    let Some(user_id) = sqlx::query_scalar::<_, i64>("SELECT id FROM users WHERE email = ? AND password_hash != ''")
        .bind(email)
        .fetch_optional(&app.db)
        .await?
    else {
        return Ok(());
    };
    // One at a time: requests sent at the same moment would all pass the check below before one of them has written.
    let _one_at_a_time = crate::billing::client_lock(user_id).await;
    // One link per five minutes: otherwise anybody who knows an address could fill its inbox from
    // this server, and each new mail would make the link of the one before useless.
    if sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM password_resets WHERE user_id = ? AND expires_at > datetime('now', '+55 minutes'))")
        .bind(user_id)
        .fetch_one(&app.db)
        .await?
    {
        return Ok(());
    }
    let token = random_token()?;
    // Loaded before the transaction: it would otherwise wait for a second connection.
    let s = crate::settings::load(&app.db).await?;
    let mut tx = app.tx().await?;
    sqlx::query("DELETE FROM password_resets WHERE user_id = ? OR expires_at < datetime('now')")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO password_resets (token_hash, user_id, expires_at) VALUES (?, ?, datetime('now', '+1 hour'))")
        .bind(sha256_hex(&token))
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    let lang = mail::user_lang(&mut *tx, user_id).await?;
    mail::send(&mut *tx, app, &s, mail::To::User(user_id), &lang, "password_reset", minijinja::context! { token }).await?;
    tx.commit().await?;
    Ok(())
}

pub async fn reset_token_valid(app: &App, token: &str) -> Result<bool> {
    let found: i64 =
        sqlx::query_scalar("SELECT count(*) FROM password_resets WHERE token_hash = ? AND expires_at > datetime('now')")
            .bind(sha256_hex(token))
            .fetch_one(&app.db)
            .await?;
    Ok(found == 1)
}

/// Sets a new password with a reset token. Returns false if the token is unknown or expired.
pub async fn reset_password(app: &App, token: &str, password: &str) -> Result<bool> {
    let mut tx = app.tx().await?;
    let user_id: Option<i64> = sqlx::query_scalar(
        "DELETE FROM password_resets WHERE token_hash = ? AND expires_at > datetime('now') RETURNING user_id",
    )
    .bind(sha256_hex(token))
    .fetch_optional(&mut *tx)
    .await?;
    let Some(user_id) = user_id else { return Ok(false) };
    set_password(&mut tx, user_id, password).await?;
    // Two-factor login set up before the address was ever confirmed is not the mailbox owner's:
    // somebody who registered their address first would lock them out with it. Only for an
    // account that is nothing yet (no staff, nothing invoiced): anywhere else the second factor
    // is what stands between a read mailbox and the account, confirmed address or not.
    let dropped = sqlx::query(
        "UPDATE users SET totp_secret = '', totp_pending = '' WHERE id = ? AND totp_secret != '' AND NOT email_verified AND NOT is_admin AND NOT is_support
         AND NOT EXISTS (SELECT 1 FROM invoices WHERE user_id = users.id)",
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    if dropped.rows_affected() > 0 {
        crate::log(&mut *tx, Some(user_id), &crate::logf("Two-factor login removed by a password reset: the address had never been confirmed", &[])).await?;
    }
    // Nor is a second address for invoices entered before: the owner's invoices would go there too.
    sqlx::query(
        "UPDATE users SET invoice_email = '' WHERE id = ? AND NOT email_verified AND NOT is_admin AND NOT is_support
         AND NOT EXISTS (SELECT 1 FROM invoices WHERE user_id = users.id)",
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    // The link proved the mailbox; from here on the second factor set up is the owner's and stays.
    sqlx::query("UPDATE users SET email_verified = 1, verify_hash = '' WHERE id = ? AND NOT email_verified").bind(user_id).execute(&mut *tx).await?;
    // Whoever holds the mailbox is not guessing: the block from wrong tries before ends here,
    // or the owner could not log in with the password they just set.
    sqlx::query("DELETE FROM login_failures WHERE email = (SELECT email FROM users WHERE id = ?)").bind(user_id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(true)
}

/// Stores a new password and logs the user out everywhere.
pub async fn set_password(conn: &mut sqlx::SqliteConnection, user_id: i64, password: &str) -> Result<()> {
    // A requested address change goes too: whoever asked for it may be the intruder the new
    // password is meant to lock out, and their link would hand them the account (new address, then reset).
    sqlx::query(
        "UPDATE users SET password_hash = ?, verify_hash = CASE WHEN pending_email != '' THEN '' ELSE verify_hash END, pending_email = '' WHERE id = ?",
    )
        .bind(hash_password(password)?)
        .bind(user_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM sessions WHERE user_id = ?").bind(user_id).execute(&mut *conn).await?;
    // Reset links mailed before are spent too: one lying in a mailbox would undo this password.
    sqlx::query("DELETE FROM password_resets WHERE user_id = ?").bind(user_id).execute(&mut *conn).await?;
    Ok(())
}

impl FromRequestParts<App> for User {
    type Rejection = Error;
    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Error> {
        // A page that was only asked for is remembered, so the login leads back to it (a link in a mail).
        let wanted = if parts.method == axum::http::Method::GET { parts.uri.path_and_query().map_or("", |p| p.as_str()) } else { "" };
        current_user(app, &parts.headers).await?.ok_or_else(|| Error::Login(wanted.to_owned()))
    }
}

impl FromRequestParts<App> for Admin {
    type Rejection = Error;
    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Error> {
        let user = User::from_request_parts(parts, app).await?;
        if user.is_admin { Ok(Admin(user)) } else { Err(Error::Forbidden) }
    }
}

impl FromRequestParts<App> for Staff {
    type Rejection = Error;
    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Error> {
        let user = User::from_request_parts(parts, app).await?;
        if user.is_admin || user.is_support { Ok(Staff(user)) } else { Err(Error::Forbidden) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_roundtrip() {
        let hash = hash_password("correct horse").unwrap();
        assert!(verify_password("correct horse", &hash));
        assert!(!verify_password("wrong", &hash));
        assert!(!verify_password("correct horse", "not a hash"));
    }

    #[tokio::test]
    async fn a_second_reset_mail_waits_five_minutes() {
        let app = crate::test_app().await;
        sqlx::query("INSERT INTO users (email, name, password_hash) VALUES ('a@b.c', 'A', 'x')").execute(&app.db).await.unwrap();
        let mails = || async { sqlx::query_scalar::<_, i64>("SELECT count(*) FROM emails").fetch_one(&app.db).await.unwrap() };
        // At the same moment too: all of them would pass the "sent already?" check before one has written.
        let (one, two, three) = tokio::join!(request_reset(&app, "a@b.c"), request_reset(&app, "a@b.c"), request_reset(&app, "a@b.c"));
        (one.unwrap(), two.unwrap(), three.unwrap());
        request_reset(&app, "a@b.c").await.unwrap();
        assert_eq!(mails().await, 1);
        // The first link still works: the second request did not replace it.
        let body: String = sqlx::query_scalar("SELECT body FROM emails").fetch_one(&app.db).await.unwrap();
        assert!(reset_token_valid(&app, body.split("/reset/").nth(1).unwrap().split_whitespace().next().unwrap()).await.unwrap());
        sqlx::query("UPDATE password_resets SET expires_at = datetime('now', '+54 minutes')").execute(&app.db).await.unwrap();
        request_reset(&app, "a@b.c").await.unwrap();
        assert_eq!(mails().await, 2, "six minutes later a new link goes out");
    }

    #[tokio::test]
    async fn a_new_password_drops_a_requested_address_change() {
        let app = crate::test_app().await;
        sqlx::query("INSERT INTO users (email, name, password_hash, pending_email, verify_hash) VALUES ('a@b.c', 'A', '', 'intruder@x.y', ?)")
            .bind(sha256_hex("link"))
            .execute(&app.db).await.unwrap();
        let mut conn = app.db.acquire().await.unwrap();
        set_password(&mut conn, 1, "new password 1").await.unwrap();
        drop(conn);
        assert!(!verify_email(&app, "link", Some(1)).await.unwrap());
        // A reset link from before the new password is spent as well.
        request_reset(&app, "a@b.c").await.unwrap();
        let body: String = sqlx::query_scalar("SELECT body FROM emails").fetch_one(&app.db).await.unwrap();
        let token = body.split("/reset/").nth(1).unwrap().split_whitespace().next().unwrap();
        let mut conn = app.db.acquire().await.unwrap();
        set_password(&mut conn, 1, "new password 2").await.unwrap();
        drop(conn);
        assert!(!reset_password(&app, token, "intruder's password").await.unwrap());
        let email: String = sqlx::query_scalar("SELECT email FROM users").fetch_one(&app.db).await.unwrap();
        assert_eq!(email, "a@b.c");
    }

    #[tokio::test]
    async fn the_profile_is_no_place_to_guess_the_password() {
        let app = crate::test_app().await;
        let hash = hash_password("old password").unwrap();
        sqlx::query("INSERT INTO users (email, name, password_hash) VALUES ('a@b.c', 'A', ?)").bind(&hash).execute(&app.db).await.unwrap();
        // The right one passes and leaves no count behind.
        assert_eq!(wrong_password(&app, 1, "old password", &hash).await.unwrap(), None);
        for _ in 0..MAX_FAILURES {
            assert!(wrong_password(&app, 1, "guess", &hash).await.unwrap().is_some_and(|why| why.contains("wrong")));
        }
        assert!(wrong_password(&app, 1, "old password", &hash).await.unwrap().is_some_and(|why| why.contains("Too many")));
    }

    #[tokio::test]
    async fn login_is_throttled_and_reset_works_once() {
        let app = crate::test_app().await;
        sqlx::query("INSERT INTO users (email, name, password_hash) VALUES ('a@b.c', 'A', ?)")
            .bind(hash_password("old password").unwrap())
            .execute(&app.db).await.unwrap();

        assert!(matches!(check_login(&app, "A@B.C", "old password", "").await.unwrap(), Login::Ok(1)));
        assert!(matches!(check_login(&app, &"a".repeat(255), "guess", "").await.unwrap(), Login::Wrong));
        let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM login_failures").fetch_one(&app.db).await.unwrap();
        assert_eq!(stored, 0, "an overlong address is not stored");
        for _ in 0..MAX_FAILURES {
            assert!(matches!(check_login(&app, "a@b.c", "guess", "").await.unwrap(), Login::Wrong));
        }
        assert!(matches!(check_login(&app, "a@b.c", "old password", "").await.unwrap(), Login::Throttled));
        sqlx::query("DELETE FROM login_failures").execute(&app.db).await.unwrap();
        // Guesses sent side by side get no more tries than guesses sent one after another.
        let guesses: Vec<_> = (0..MAX_FAILURES * 4).map(|_| { let app = app.clone(); tokio::spawn(async move { check_login(&app, "a@b.c", "guess", "").await.unwrap() }) }).collect();
        let mut looked_at = 0;
        for guess in guesses {
            looked_at += matches!(guess.await.unwrap(), Login::Wrong) as i64;
        }
        assert_eq!(looked_at, MAX_FAILURES);
        // The block stays: the new password set by the link below lifts it.

        request_reset(&app, "nobody@b.c").await.unwrap();
        request_reset(&app, "a@b.c").await.unwrap();
        let body: String = sqlx::query_scalar("SELECT body FROM emails").fetch_one(&app.db).await.unwrap();
        let token = body.split("/reset/").nth(1).unwrap().split_whitespace().next().unwrap();
        assert!(!reset_password(&app, "wrong-token", "new password 1").await.unwrap());
        // Two-factor login of an account that is staff, or was invoiced, outlives the reset also
        // with an address never confirmed; on an account that is nothing yet it does not.
        sqlx::query("INSERT INTO users (email, name, password_hash, is_admin, totp_secret) VALUES ('boss@b.c', 'Boss', 'x', 1, 'S'), ('new@b.c', 'New', 'x', 0, 'S')").execute(&app.db).await.unwrap();
        for email in ["boss@b.c", "new@b.c"] {
            sqlx::query("INSERT INTO password_resets (user_id, token_hash, expires_at) SELECT id, ?, datetime('now', '+1 hour') FROM users WHERE email = ?").bind(sha256_hex(email)).bind(email).execute(&app.db).await.unwrap();
            assert!(reset_password(&app, email, "new password 9").await.unwrap());
        }
        let kept: Vec<(String, String, bool)> = sqlx::query_as("SELECT email, totp_secret, email_verified FROM users WHERE email IN ('boss@b.c', 'new@b.c') ORDER BY email").fetch_all(&app.db).await.unwrap();
        assert_eq!(kept, [("boss@b.c".into(), "S".into(), true), ("new@b.c".into(), String::new(), true)]);
        assert!(reset_password(&app, token, "new password 1").await.unwrap());
        assert!(!reset_password(&app, token, "new password 2").await.unwrap(), "token is single use");
        assert!(matches!(check_login(&app, "a@b.c", "new password 1", "").await.unwrap(), Login::Ok(1)));

        // With two-factor login the password alone is not enough, and a code works once.
        sqlx::query("UPDATE users SET totp_secret = 'GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ'").execute(&app.db).await.unwrap();
        let login = |code: String| {
            let app = app.clone();
            async move { check_login(&app, "a@b.c", "new password 1", &code).await.unwrap() }
        };
        assert!(matches!(login(String::new()).await, Login::NeedCode));
        assert!(matches!(login("000000".into()).await, Login::NeedCode));
        assert!(matches!(check_login(&app, "a@b.c", "wrong", "123456").await.unwrap(), Login::Wrong));
        let code = crate::totp::current("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ", now_unix().unwrap());
        // The same code at the same moment from two places: one of them gets in.
        let both = tokio::join!(tokio::spawn(login(code.clone())), tokio::spawn(login(code.clone())));
        assert_eq!(matches!(both.0.unwrap(), Login::Ok(1)) as u8 + matches!(both.1.unwrap(), Login::Ok(1)) as u8, 1);
        assert!(matches!(login(code).await, Login::NeedCode), "replayed code");
    }

    #[tokio::test]
    async fn a_link_sent_to_the_old_address_does_not_confirm_a_new_one() {
        let app = crate::test_app().await;
        sqlx::query("INSERT INTO users (email, name, password_hash, pending_email, verify_hash) VALUES ('me@x.de', 'A', 'x', 'victim@y.de', 'h')")
            .execute(&app.db).await.unwrap();
        send_verification(&app, 1).await.unwrap();
        let (to, body): (String, String) = sqlx::query_as("SELECT to_addr, body FROM emails").fetch_one(&app.db).await.unwrap();
        assert_eq!(to, "me@x.de");
        assert!(verify_email(&app, body.split("/verify/").nth(1).unwrap().split_whitespace().next().unwrap(), None).await.unwrap());
        let (email, verified): (String, bool) = sqlx::query_as("SELECT email, email_verified FROM users").fetch_one(&app.db).await.unwrap();
        assert_eq!((email.as_str(), verified), ("me@x.de", true));
    }
}
