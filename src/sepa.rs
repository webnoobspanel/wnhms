//! SEPA direct debit. Clients give a mandate in their profile; the admin downloads a collection
//! file (pain.008) with the open invoices of those clients and uploads it to the bank.

use crate::auth::{Admin, User};
use crate::i18n::tr;
use crate::settings::{self, Settings};
use crate::web::{bad, redirect, render, Error, Page};
use crate::{billing, logf, App};
use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Form, Router};
use minijinja::{context, value::Serde, Value};
use serde::Deserialize;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/profile/sepa", post(mandate_give))
        .route("/profile/sepa/revoke", post(mandate_revoke))
        .route("/admin/sepa", get(overview).post(file_new))
        .route("/admin/sepa/{file}", get(file_download))
        .route("/admin/sepa/{file}/paid", post(file_paid))
        .route("/admin/invoices/{id}/sepa-failed", post(debit_failed))
}

/// On when the creditor ID and a valid IBAN of ours are in the settings.
pub fn enabled(s: &Settings) -> bool {
    !s["sepa_creditor_id"].trim().is_empty() && iban(&s["sepa_iban"]).is_some()
}

/// A valid IBAN without spaces and in capitals, or None.
pub fn iban(input: &str) -> Option<String> {
    let iban = input.split_whitespace().collect::<String>().to_uppercase();
    let shape = (15..=34).contains(&iban.len())
        && iban.bytes().all(|b| b.is_ascii_alphanumeric())
        && iban[..2].bytes().all(|b| b.is_ascii_uppercase())
        && iban[2..4].bytes().all(|b| b.is_ascii_digit());
    if !shape {
        return None;
    }
    // ISO 7064 mod 97-10: country code and check digits go to the end, letters count as 10..35.
    let rest = iban[4..].bytes().chain(iban[..4].bytes()).fold(0u32, |rest, b| match b {
        b'0'..=b'9' => (rest * 10 + u32::from(b - b'0')) % 97,
        _ => (rest * 100 + u32::from(b - b'A') + 10) % 97,
    });
    (rest == 1).then_some(iban)
}

/// "DE89 … 3000": enough to recognise the account, not enough to use it.
fn masked(iban: &str) -> String {
    format!("{} … {}", &iban[..4], &iban[iban.len() - 4..])
}

pub fn reference(mandate_id: i64) -> String {
    format!("WN-{mandate_id:06}")
}

/// SEPA files allow basic Latin letters, digits and a few signs only.
fn text(input: &str, max: usize) -> String {
    let mut out = String::new();
    for c in input.chars() {
        match c {
            'ä' => out += "ae",
            'ö' => out += "oe",
            'ü' => out += "ue",
            'Ä' => out += "Ae",
            'Ö' => out += "Oe",
            'Ü' => out += "Ue",
            'ß' => out += "ss",
            c if c.is_ascii_alphanumeric() || "/-?:().,'+ ".contains(c) => out.push(c),
            _ => out.push(' '),
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(max).collect()
}

pub struct Debit {
    pub invoice: String,
    pub cents: i64,
    pub mandate: String,
    /// ISO date the mandate was given.
    pub signed: String,
    pub holder: String,
    pub iban: String,
}

fn euros(cents: i64) -> String {
    format!("{}.{:02}", cents / 100, cents % 100)
}

/// A collection file in the format pain.008.001.08 (SEPA core direct debit, recurring).
/// `created` is an ISO date-time, `collect_on` an ISO date.
pub fn pain008(id: &str, created: &str, collect_on: &str, creditor: &str, creditor_iban: &str, creditor_id: &str, debits: &[Debit]) -> String {
    let creditor = text(creditor, 70);
    let (count, sum) = (debits.len(), euros(debits.iter().map(|d| d.cents).sum()));
    // No BIC: inside SEPA the IBAN is enough, and the format wants this placeholder then.
    let agent = "<FinInstnId><Othr><Id>NOTPROVIDED</Id></Othr></FinInstnId>";
    let mut xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Document xmlns="urn:iso:std:iso:20022:tech:xsd:pain.008.001.08">
<CstmrDrctDbtInitn>
<GrpHdr><MsgId>{id}</MsgId><CreDtTm>{created}</CreDtTm><NbOfTxs>{count}</NbOfTxs><CtrlSum>{sum}</CtrlSum><InitgPty><Nm>{creditor}</Nm></InitgPty></GrpHdr>
<PmtInf><PmtInfId>{id}</PmtInfId><PmtMtd>DD</PmtMtd><NbOfTxs>{count}</NbOfTxs><CtrlSum>{sum}</CtrlSum>
<PmtTpInf><SvcLvl><Cd>SEPA</Cd></SvcLvl><LclInstrm><Cd>CORE</Cd></LclInstrm><SeqTp>RCUR</SeqTp></PmtTpInf>
<ReqdColltnDt>{collect_on}</ReqdColltnDt>
<Cdtr><Nm>{creditor}</Nm></Cdtr><CdtrAcct><Id><IBAN>{creditor_iban}</IBAN></Id></CdtrAcct><CdtrAgt>{agent}</CdtrAgt>
<ChrgBr>SLEV</ChrgBr>
<CdtrSchmeId><Id><PrvtId><Othr><Id>{creditor_id}</Id><SchmeNm><Prtry>SEPA</Prtry></SchmeNm></Othr></PrvtId></Id></CdtrSchmeId>
"#,
        creditor_id = text(creditor_id, 35),
    );
    for d in debits {
        xml += &format!(
            "<DrctDbtTxInf><PmtId><EndToEndId>{invoice}</EndToEndId></PmtId><InstdAmt Ccy=\"EUR\">{amount}</InstdAmt>\
             <DrctDbtTx><MndtRltdInf><MndtId>{mandate}</MndtId><DtOfSgntr>{signed}</DtOfSgntr></MndtRltdInf></DrctDbtTx>\
             <DbtrAgt>{agent}</DbtrAgt><Dbtr><Nm>{holder}</Nm></Dbtr><DbtrAcct><Id><IBAN>{iban}</IBAN></Id></DbtrAcct>\
             <RmtInf><Ustrd>{purpose}</Ustrd></RmtInf></DrctDbtTxInf>\n",
            invoice = text(&d.invoice, 35),
            amount = euros(d.cents),
            mandate = text(&d.mandate, 35),
            signed = d.signed,
            holder = text(&d.holder, 70),
            iban = d.iban,
            purpose = text(&format!("{creditor} {}", d.invoice), 140),
        );
    }
    xml + "</PmtInf>\n</CstmrDrctDbtInitn>\n</Document>\n"
}

/// The client's valid mandate as (reference, masked IBAN, date), if direct debit is on.
pub async fn mandate(app: &App, s: &Settings, user_id: i64) -> Result<Option<(String, String, String)>, sqlx::Error> {
    if !enabled(s) {
        return Ok(None);
    }
    let row: Option<(i64, String, String)> =
        sqlx::query_as("SELECT id, iban, date(signed_at) FROM mandates WHERE user_id = ? AND revoked_at IS NULL").bind(user_id).fetch_optional(&app.db).await?;
    Ok(row.map(|(id, iban, signed)| (reference(id), masked(&iban), signed)))
}

/// What the profile page shows about direct debit.
pub async fn profile_ctx(app: &App, user: &User) -> Result<Value, Error> {
    let s = settings::load(&app.db).await?;
    Ok(context! {
        enabled => enabled(&s),
        creditor => s["company_name"].as_str(),
        creditor_id => s["sepa_creditor_id"].trim(),
        mandate => Serde(mandate(app, &s, user.id).await?),
    })
}

#[derive(Deserialize)]
struct MandateForm {
    holder: String,
    iban: String,
    #[serde(default)]
    accept: Option<String>,
}

async fn mandate_give(State(app): State<App>, user: User, Form(form): Form<MandateForm>) -> Page {
    let s = settings::load(&app.db).await?;
    if !enabled(&s) {
        return Err(Error::NotFound);
    }
    let iban = iban(&form.iban).ok_or_else(|| bad(tr("This IBAN is not valid. Please check it.")))?;
    // The bank format takes 70 characters; more is not a name.
    if text(&form.holder, 70).is_empty() || form.holder.trim().chars().count() > 70 {
        return Err(bad(tr("Please enter the account holder.")));
    }
    if form.accept.is_none() {
        return Err(bad(tr("Please confirm the direct debit mandate.")));
    }
    let mut tx = app.tx().await?;
    sqlx::query("UPDATE mandates SET revoked_at = datetime('now') WHERE user_id = ? AND revoked_at IS NULL").bind(user.id).execute(&mut *tx).await?;
    let id = sqlx::query("INSERT INTO mandates (user_id, iban, holder) VALUES (?, ?, ?)")
        .bind(user.id)
        .bind(&iban)
        .bind(form.holder.trim())
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
    // The log line is the record of who gave the mandate and when.
    crate::log(&mut *tx, Some(user.id), &logf("SEPA mandate {} given for {}", &[&reference(id), &masked(&iban)])).await?;
    tx.commit().await?;
    redirect("/profile")
}

async fn mandate_revoke(State(app): State<App>, user: User) -> Page {
    let revoked = sqlx::query("UPDATE mandates SET revoked_at = datetime('now') WHERE user_id = ? AND revoked_at IS NULL").bind(user.id).execute(&app.db).await?;
    if revoked.rows_affected() > 0 {
        crate::log(&app.db, Some(user.id), &logf("SEPA mandate revoked by client #{}", &[&user.id.to_string()])).await?;
    }
    redirect("/profile")
}

/// Open invoices of clients with a mandate that are in no file yet.
/// Not the renewal of a service its client has cancelled to the end of the term: that period
/// never starts, and the invoice is dropped when the service ends.
pub(crate) const COLLECTABLE: &str = "v.status = 'unpaid' AND v.total_cents > 0 AND v.sepa_file_id IS NULL
    AND EXISTS (SELECT 1 FROM mandates m WHERE m.user_id = v.user_id AND m.revoked_at IS NULL)
    AND NOT EXISTS (SELECT 1 FROM invoice_items i JOIN services s ON s.id = i.service_id
                    WHERE i.invoice_id = v.id AND s.cancel_at_period_end AND i.period = s.next_due)
    AND (v.topup OR NOT EXISTS (SELECT 1 FROM settings WHERE key = 'prepaid_only' AND value = '1'))";

async fn overview(State(app): State<App>, Admin(user): Admin) -> Page {
    let s = settings::load(&app.db).await?;
    let waiting: Vec<(i64, String, i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT v.id, u.name, v.total_cents, v.due_date FROM invoices v JOIN users u ON u.id = v.user_id WHERE {COLLECTABLE} ORDER BY v.id"
    )))
    .fetch_all(&app.db)
    .await?;
    let waiting: Vec<(i64, String, String, i64, String)> =
        waiting.into_iter().map(|(id, name, total, due)| (id, settings::invoice_number(&s, id), name, total, due)).collect();
    // Per file: how much it collects and how many of its invoices are still unpaid.
    let files: Vec<(i64, String, String, i64, i64, i64, bool)> = sqlx::query_as(
        "SELECT f.id, f.collect_on, date(f.created_at), count(v.id), coalesce(sum(v.total_cents), 0), coalesce(sum(v.status = 'unpaid'), 0), f.confirmed_at IS NOT NULL
         FROM sepa_files f LEFT JOIN invoices v ON v.sepa_file_id = f.id GROUP BY f.id ORDER BY f.id DESC LIMIT 24",
    )
    .fetch_all(&app.db)
    .await?;
    let collecting: Vec<(i64, i64, String, i64)> = sqlx::query_as(
        "SELECT v.id, v.sepa_file_id, u.name, v.total_cents FROM invoices v JOIN users u ON u.id = v.user_id
         WHERE v.status = 'unpaid' AND v.sepa_file_id > 0 ORDER BY v.id",
    )
    .fetch_all(&app.db)
    .await?;
    let collecting: Vec<(i64, String, i64, String, i64)> =
        collecting.into_iter().map(|(id, file, name, total)| (id, settings::invoice_number(&s, id), file, name, total)).collect();
    // Three days for the bank, and late enough that the file takes at least the first waiting invoice.
    let soonest: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT max(date('now', 'localtime', '+3 days'), coalesce((SELECT min(v.due_date) FROM invoices v WHERE {COLLECTABLE}), ''))"
    )))
    .fetch_one(&app.db)
    .await?;
    let ctx = context! { enabled => enabled(&s), waiting => Serde(waiting), collecting => Serde(collecting), files => Serde(files), soonest };
    render(&app, "admin/sepa.html", Some(&user), ctx).await
}

#[derive(Deserialize)]
struct FileForm {
    collect_on: String,
}

/// Puts every collectable invoice into a new file. The invoices stay unpaid until the admin
/// confirms that the bank paid out.
async fn file_new(State(app): State<App>, Admin(user): Admin, Form(form): Form<FileForm>) -> Page {
    let s = settings::load(&app.db).await?;
    if !enabled(&s) {
        return Err(Error::NotFound);
    }
    let mut tx = app.tx().await?;
    let (date_ok, created): (bool, String) =
        sqlx::query_as("SELECT coalesce(date(?1) = ?1 AND ?1 > date('now', 'localtime'), 0), strftime('%Y-%m-%dT%H:%M:%S', 'now', 'localtime')").bind(&form.collect_on).fetch_one(&mut *tx).await?;
    if !date_ok {
        return Err(bad(tr("The collection date must be a day after today.")));
    }
    let file = sqlx::query("INSERT INTO sepa_files (collect_on, xml) VALUES (?, '')").bind(&form.collect_on).execute(&mut *tx).await?.last_insert_rowid();
    // Not before its due date: that is what the invoice mail announced to the client.
    sqlx::query(sqlx::AssertSqlSafe(format!("UPDATE invoices AS v SET sepa_file_id = ?1 WHERE {COLLECTABLE} AND v.due_date <= ?2")))
        .bind(file)
        .bind(&form.collect_on)
        .execute(&mut *tx)
        .await?;
    let rows: Vec<(i64, i64, i64, String, String, String)> = sqlx::query_as(
        "SELECT v.id, v.total_cents, m.id, m.iban, m.holder, date(m.signed_at) FROM invoices v
         JOIN mandates m ON m.user_id = v.user_id AND m.revoked_at IS NULL WHERE v.sepa_file_id = ? ORDER BY v.id",
    )
    .bind(file)
    .fetch_all(&mut *tx)
    .await?;
    if rows.is_empty() {
        return Err(bad(tr("No waiting invoice is due by that day.")));
    }
    let debits: Vec<Debit> = rows
        .into_iter()
        .map(|(id, cents, mandate, iban, holder, signed)| Debit { invoice: settings::invoice_number(&s, id), cents, mandate: reference(mandate), signed, holder, iban })
        .collect();
    let creditor_iban = iban(&s["sepa_iban"]).unwrap_or_default();
    let xml = pain008(&format!("WN-{file}-{}", created.replace(['-', ':', 'T'], "")), &created, &form.collect_on, &s["company_name"], &creditor_iban, s["sepa_creditor_id"].trim(), &debits);
    sqlx::query("UPDATE sepa_files SET xml = ? WHERE id = ?").bind(xml).bind(file).execute(&mut *tx).await?;
    crate::log(&mut *tx, Some(user.id), &logf("SEPA collection file #{} made with {} direct debits", &[&file.to_string(), &debits.len().to_string()])).await?;
    tx.commit().await?;
    redirect("/admin/sepa")
}

/// `/admin/sepa/3.xml`
async fn file_download(State(app): State<App>, Admin(_): Admin, Path(file): Path<String>) -> Page {
    let id: i64 = file.strip_suffix(".xml").and_then(|id| id.parse().ok()).ok_or(Error::NotFound)?;
    let xml: String = sqlx::query_scalar("SELECT xml FROM sepa_files WHERE id = ?").bind(id).fetch_optional(&app.db).await?.ok_or(Error::NotFound)?;
    let headers = [
        (axum::http::header::CONTENT_TYPE, "application/xml; charset=utf-8".to_owned()),
        (axum::http::header::CONTENT_DISPOSITION, format!("attachment; filename=\"sepa-{id}.xml\"")),
    ];
    Ok(axum::response::IntoResponse::into_response((headers, xml)))
}

/// The bank paid out: every invoice of the file that is still open becomes paid.
async fn file_paid(State(app): State<App>, Admin(user): Admin, Path(file): Path<i64>) -> Page {
    let open: Vec<i64> = sqlx::query_scalar("SELECT id FROM invoices WHERE sepa_file_id = ? AND status = 'unpaid' AND ? > 0").bind(file).bind(file).fetch_all(&app.db).await?;
    for invoice_id in open {
        billing::mark_paid(&app, invoice_id, "sepa", Some(user.id)).await?;
    }
    // In the file, but paid another way or cancelled before the bank paid out: the debit took
    // that money all the same. Nothing here can send it back, so the team is told (once).
    let s = settings::load(&app.db).await?;
    let twice: Vec<i64> = sqlx::query_scalar("SELECT id FROM invoices WHERE sepa_file_id = ?1 AND ?1 > 0 AND status IN ('paid', 'cancelled') AND coalesce(gateway, '') != 'sepa'")
        .bind(file)
        .fetch_all(&app.db)
        .await?;
    for invoice_id in twice {
        #[rustfmt::skip] // the i18n test needs the key right behind the opening parenthesis
        let note = logf("Invoice {} was collected with SEPA file #{}, but was paid another way or cancelled before. The client has paid twice: send the debit back.", &[&settings::invoice_number(&s, invoice_id), &file.to_string()]);
        if !sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM activity WHERE text = ?)").bind(&note).fetch_one(&app.db).await? {
            crate::log(&app.db, Some(user.id), &note).await?;
        }
    }
    sqlx::query("UPDATE sepa_files SET confirmed_at = coalesce(confirmed_at, datetime('now', 'localtime')) WHERE id = ?").bind(file).execute(&app.db).await?;
    redirect("/admin/sepa")
}

/// A debit came back: the invoice leaves direct debit for good and the client pays another way.
async fn debit_failed(State(app): State<App>, Admin(user): Admin, Path(id): Path<i64>) -> Page {
    let s = settings::load(&app.db).await?;
    if debit_returned(&app, &s, id).await? {
        crate::log(&app.db, Some(user.id), &logf("Direct debit failed for invoice {}", &[&settings::invoice_number(&s, id)])).await?;
    }
    redirect(&format!("/invoices/{id}"))
}

/// Takes the invoice out of direct debit and tells the client. Until now they were told to do
/// nothing, and a returned debit comes back long after the due date: so the invoice gets a new
/// due date a week from now and its reminders start over, instead of a suspension the same hour.
async fn debit_returned(app: &App, s: &Settings, id: i64) -> anyhow::Result<bool> {
    let mut tx = app.tx().await?;
    let row: Option<(i64, i64, String)> = sqlx::query_as(
        "UPDATE invoices SET sepa_file_id = 0, reminders = 0, due_date = max(due_date, date('now', 'localtime', '+7 days'))
         WHERE id = ? AND status = 'unpaid' AND sepa_file_id > 0 RETURNING user_id, total_cents, due_date",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((user_id, total_cents, due_date)) = row else { return Ok(false) };
    let lang = crate::mail::user_lang(&mut *tx, user_id).await?;
    let ctx = context! { id, number => settings::invoice_number(s, id), total_cents, due_date };
    crate::mail::send(&mut *tx, app, s, crate::mail::To::User(user_id), &lang, "debit_failed", ctx).await?;
    tx.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_returned_debit_gives_the_client_a_week_and_a_mail() {
        let app = crate::test_app().await;
        sqlx::query("INSERT INTO users (email, name, password_hash) VALUES ('a@b.c', 'A', 'x')").execute(&app.db).await.unwrap();
        let s = settings::load(&app.db).await.unwrap();
        let id = billing::manual_invoice(&app, 1, "Setup", 1500, "2020-01-01").await.unwrap();
        assert!(!debit_returned(&app, &s, id).await.unwrap(), "not in a collection file: nothing to take back");
        sqlx::query("UPDATE invoices SET sepa_file_id = 3, reminders = 2").execute(&app.db).await.unwrap();
        assert!(debit_returned(&app, &s, id).await.unwrap());
        let (file, reminders, week): (i64, i64, bool) =
            sqlx::query_as("SELECT sepa_file_id, reminders, due_date = date('now', 'localtime', '+7 days') FROM invoices").fetch_one(&app.db).await.unwrap();
        assert_eq!((file, reminders, week), (0, 0, true));
        let mail: String = sqlx::query_scalar("SELECT subject || body FROM emails ORDER BY id DESC").fetch_one(&app.db).await.unwrap();
        assert!(mail.contains("Direct debit failed") && mail.contains("15.00"), "{mail}");
        // Suspension counts from the new due date, so tomorrow's run leaves the client alone.
        assert!(!debit_returned(&app, &s, id).await.unwrap(), "once");
    }

    #[test]
    fn iban_check() {
        assert_eq!(iban(" de89 3704 0044 0532 0130 00 ").as_deref(), Some("DE89370400440532013000"));
        assert_eq!(iban("GB82 WEST 1234 5698 7654 32").as_deref(), Some("GB82WEST12345698765432"));
        for wrong in ["DE89370400440532013001", "DE8937040044053201300", "", "1234", "DE89 3704 0044 0532 0130 0ß"] {
            assert_eq!(iban(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn file_has_only_sepa_characters_and_the_sums() {
        let debit = |invoice: &str, cents| Debit {
            invoice: invoice.into(),
            cents,
            mandate: reference(7),
            signed: "2026-01-02".into(),
            holder: "Jürgen & <Söhne> GmbH".into(),
            iban: "DE89370400440532013000".into(),
        };
        let xml = pain008("WN-1", "2026-03-01T10:00:00", "2026-03-05", "Müller \"Hosting\" & Co", "DE89370400440532013000", "DE98ZZZ09999999999", &[debit("RE-00001", 1190), debit("RE-00002", 5)]);
        assert!(xml.contains("<NbOfTxs>2</NbOfTxs><CtrlSum>11.95</CtrlSum>"));
        assert!(xml.contains("<Nm>Juergen Soehne GmbH</Nm>") && xml.contains("<Nm>Mueller Hosting Co</Nm>"));
        assert!(xml.contains("<InstdAmt Ccy=\"EUR\">0.05</InstdAmt>") && xml.contains("<MndtId>WN-000007</MndtId>"));
        assert!(xml.contains("<Ustrd>Mueller Hosting Co RE-00002</Ustrd>") && !xml.contains('&'));
        // For checking the file against the official schema by hand.
        if let Ok(path) = std::env::var("SEPA_SAMPLE") {
            std::fs::write(path, xml).unwrap();
        }
    }
}
