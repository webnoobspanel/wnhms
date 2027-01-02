//! E-invoices: an invoice or cancellation document as XRechnung (EN 16931 in UBL syntax), the
//! structured form German law asks for between businesses. The file is written by the template
//! `einvoice.xml`; this module works out what goes into it.

use crate::i18n::{self, tr};
use crate::settings::Settings;
use crate::{billing, sepa, web, App};
use anyhow::Result;
use serde::Serialize;

/// "Weg 1\n12345 Ort" -> ("Weg 1", "12345", "Ort"): the standard wants street, postcode and city
/// apart. None unless the last line is a postcode and a city.
fn postal(address: &str) -> Option<(String, String, String)> {
    let mut lines: Vec<&str> = address.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let (code, city) = lines.pop()?.split_once(' ')?;
    let is_code = code.len() <= 10 && code.bytes().filter(u8::is_ascii_digit).count() >= 3;
    (is_code && !city.trim().is_empty()).then(|| (lines.join(", "), code.to_owned(), city.trim().to_owned()))
}

/// The IBAN in free text like "IBAN: DE89 3704 0044 0532 0130 00, BIC COBADEFFXXX".
pub(crate) fn find_iban(text: &str) -> Option<String> {
    let words: Vec<&str> = text.split_whitespace().map(|w| w.trim_matches(|c: char| !c.is_ascii_alphanumeric())).collect();
    (0..words.len()).find_map(|start| {
        let mut joined = String::new();
        words[start..].iter().take(9).find_map(|word| {
            joined.push_str(word);
            // A German IBAN has 22 characters; the length keeps a chance hit of the check digits out.
            sepa::iban(&joined).filter(|iban| !iban.starts_with("DE") || iban.len() == 22)
        })
    })
}

/// Net amounts of gross items that add up exactly to the invoice's net amount, as the standard
/// demands: each is rounded on its own, and the cents rounding leaves over go to the largest item.
fn line_nets(gross: &[i64], rate_bp: i64, net_total: i64) -> Vec<i64> {
    let mut nets: Vec<i64> = gross.iter().map(|g| billing::net_of_gross(*g, rate_bp)).collect();
    if let Some(largest) = (0..nets.len()).max_by_key(|n| nets[*n].abs()) {
        nets[largest] += net_total - nets.iter().sum::<i64>();
    }
    nets
}

/// 1234 -> "12.34"
fn amount(cents: i64) -> String {
    format!("{}{}.{:02}", if cents < 0 { "-" } else { "" }, cents.abs() / 100, cents.abs() % 100)
}

/// XML 1.0 has no place for control characters, whatever someone pasted into a form.
fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control() || *c == '\n').collect()
}

#[derive(Serialize)]
struct Party {
    name: String,
    street: String,
    postcode: String,
    city: String,
    country: String,
    email: String,
    /// VAT ID or, for the seller, the tax number.
    tax_id: String,
    /// Whether `tax_id` is a VAT ID ("DE123456789") and not a national tax number.
    vat: bool,
    phone: String,
}

#[derive(Serialize)]
struct Line {
    name: String,
    details: String,
    /// 1, or -1 for a discount or a cancelled item: the standard has no negative prices.
    quantity: i8,
    net: String,
    price: String,
    from: Option<String>,
    to: Option<String>,
}

/// "ATU12345678" -> "AT". Greece's VAT IDs start with EL.
/// A client's country as typed into a form: empty, or two letters.
pub fn country(typed: &str) -> Option<String> {
    let code = typed.trim().to_ascii_uppercase();
    (code.is_empty() || code.len() == 2 && code.bytes().all(|b| b.is_ascii_uppercase())).then_some(code)
}

fn vat_country(vat_id: &str) -> Option<String> {
    let code = vat_id.trim().get(..2)?.to_ascii_uppercase();
    code.bytes().all(|b| b.is_ascii_uppercase()).then(|| if code == "EL" { "GR".into() } else { code })
}

/// The invoice as an XRechnung file: name and content. If details the standard insists on are
/// missing, the list of them instead, in the current language.
pub async fn xml(app: &App, s: &Settings, invoice: &web::Invoice, lang: String) -> Result<std::result::Result<(String, String), Vec<String>>> {
    let items: Vec<(String, i64, String, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT description, amount_cents, details, period, period_end FROM invoice_items WHERE invoice_id = ? ORDER BY id")
            .bind(invoice.id)
            .fetch_all(&app.db)
            .await?;
    // Closed invoices name seller and buyer as they were then, like the page and the PDF do.
    let (name, company, address, vat_id, parties): (String, String, String, String, String) =
        sqlx::query_as("SELECT u.name, u.company, u.address, u.vat_id, v.parties FROM invoices v JOIN users u ON u.id = v.user_id WHERE v.id = ?")
            .bind(invoice.id)
            .fetch_one(&app.db)
            .await?;
    // What the client wants named: a public authority its Leitweg-ID. Else the client number.
    let (reference, country): (String, String) =
        sqlx::query_as("SELECT buyer_reference, country FROM users WHERE id = ?").bind(invoice.user_id).fetch_one(&app.db).await?;
    let frozen: serde_json::Value = serde_json::from_str(&parties).unwrap_or_default();
    let then_or = |key: &str, now: &str| clean(frozen[key].as_str().unwrap_or(now).trim());
    let (name, company, vat_id) = (then_or("name", &name), then_or("company", &company), then_or("vat_id", &vat_id));
    let (reference, country) = (then_or("reference", &reference), then_or("country", &country));
    let seller_tax_id = then_or("seller_tax_id", &s["tax_id"]);
    let seller_country = then_or("seller_country", &s["company_country"]).to_ascii_uppercase();
    // The sender of our mails, else the team's address.
    // Contact and bank details are frozen under their setting's name; `raw` keeps line breaks.
    let raw = |key: &str| frozen[key].as_str().unwrap_or(&s[key]).trim().to_owned();
    let seller_phone = raw("company_phone");
    let seller_email = raw("mail_from").parse::<lettre::message::Mailbox>().map(|m| m.email.to_string()).unwrap_or_else(|_| raw("admin_email"));

    let mut missing = vec![];
    let seller_address = postal(&then_or("seller_address", &s["company_address"]));
    if seller_address.is_none() {
        missing.push(tr("the company address, with postcode and city as its last line"));
    }
    if seller_tax_id.is_empty() {
        missing.push(tr("the company's tax number or VAT ID"));
    }
    if seller_phone.is_empty() {
        missing.push(tr("the company's phone number"));
    }
    if seller_country.len() != 2 || !seller_country.bytes().all(|b| b.is_ascii_uppercase()) {
        missing.push(tr("the company's country as a two-letter code such as DE"));
    }
    if !seller_email.contains('@') {
        missing.push(tr("an email address of the company (the sender of mails or the team's address)"));
    }
    let buyer_address = postal(&then_or("address", &address));
    if buyer_address.is_none() {
        missing.push(tr("the client's address, with postcode and city as its last line"));
    }
    if items.is_empty() {
        missing.push(tr("an invoice item"));
    }
    let (Some(seller_address), Some(buyer_address), true) = (seller_address, buyer_address, missing.is_empty()) else {
        return Ok(Err(missing));
    };

    let party = |name: String, (street, postcode, city): (String, String, String), country: String, email: &str, tax_id: String, phone: &str| Party {
        vat: vat_country(&tax_id).is_some(),
        name,
        street,
        postcode,
        city,
        country,
        email: clean(email),
        tax_id: tax_id.split_whitespace().collect(),
        phone: clean(phone.trim()),
    };
    let buyer_country = if country.is_empty() { vat_country(&vat_id).unwrap_or_else(|| seller_country.clone()) } else { country };
    let seller = party(then_or("seller_name", &s["company_name"]), seller_address, seller_country, &seller_email, seller_tax_id, &seller_phone);
    let buyer = party(if company.is_empty() { name } else { company }, buyer_address, buyer_country, &invoice.email, vat_id, "");

    let net_total = invoice.total_cents - invoice.tax_cents;
    let gross: Vec<i64> = items.iter().map(|item| item.1).collect();
    let lines: Vec<Line> = items
        .into_iter()
        .zip(line_nets(&gross, invoice.tax_rate_bp, net_total))
        .map(|((description, _, details, from, to), net)| Line {
            name: clean(&description),
            details: clean(details.trim()),
            quantity: if net < 0 { -1 } else { 1 },
            net: amount(net),
            price: amount(net.abs()),
            // A single service date is a period of one day.
            to: to.or_else(|| from.clone()),
            from,
        })
        .collect();
    // S = standard rate, E = exempt (small business), AE = reverse charge, Z = zero rated.
    let (category, reason) = match (invoice.small_business, invoice.reverse_charge, invoice.tax_rate_bp) {
        (true, ..) => ("E", "Under § 19 UStG no VAT is charged."),
        (_, true, _) => ("AE", "Reverse charge: the recipient of the service owes the VAT."),
        (_, _, 0) => ("Z", ""),
        _ => ("S", ""),
    };
    let paid = if invoice.paid_at.is_some() && invoice.cancels.is_none() { invoice.total_cents } else { 0 };
    // Nothing is to be paid on a cancelled invoice (an expired order) or on a cancellation document.
    let transfer = invoice.status != "cancelled" && web::client::asks_for_transfer(app, s, invoice).await?;
    let ctx = minijinja::context! {
        number => clean(&invoice.number),
        date => &invoice.created_at[..10],
        due => &invoice.due_date,
        cancels => invoice.cancels.map(|id| crate::settings::invoice_number(s, id)),
        reference => if reference.is_empty() { invoice.user_id.to_string() } else { reference },
        seller => minijinja::value::Serde(seller),
        buyer => minijinja::value::Serde(buyer),
        // 58 = SEPA credit transfer, 1 = not specified (no IBAN known).
        // Also 1 when a direct debit, a saved card or credit pays it: software that follows a 58 transfers the amount a second time.
        // Where the money goes is never history: an open invoice names today's account, also
        // when its parties were frozen early (reverse charge), as its page and PDF do.
        iban => (if invoice.status == "unpaid" { find_iban(&s["bank_details"]).or_else(|| sepa::iban(&s["sepa_iban"])) } else { find_iban(&raw("bank_details")).or_else(|| sepa::iban(&raw("sepa_iban"))) }).filter(|_| transfer),
        category,
        reason,
        percent => format!("{}", invoice.tax_rate_bp as f64 / 100.0),
        net => amount(net_total),
        tax => amount(invoice.tax_cents),
        total => amount(invoice.total_cents),
        paid => amount(paid),
        payable => amount(invoice.total_cents - paid),
        lines => minijinja::value::Serde(lines),
    };
    let template = app.tpl.get_template("einvoice.xml")?;
    let file = i18n::sync_scope(lang, || template.render(ctx))?;
    let name: String = invoice.number.chars().filter(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c)).collect();
    Ok(Ok((format!("{name}.xml"), file)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_and_ibans_are_found_in_free_text() {
        assert_eq!(postal("Weg 1\n\n 12345 Bad Ort \n"), Some(("Weg 1".into(), "12345".into(), "Bad Ort".into())));
        assert_eq!(postal("c/o Kim\nWeg 1\nA-1010 Wien").unwrap(), ("c/o Kim, Weg 1".into(), "A-1010".into(), "Wien".into()));
        for no in ["", "Weg 1", "Weg 1\nBerlin", "12345", "Weg 12 a"] {
            assert_eq!(postal(no), None, "{no}");
        }
        let iban = Some("DE89370400440532013000".to_owned());
        assert_eq!(find_iban("Musterbank\nIBAN: DE89 3704 0044 0532 0130 00, BIC COBADEFFXXX"), iban);
        assert_eq!(find_iban("Konto bei der DE Bank (de89370400440532013000)"), iban);
        assert_eq!(find_iban("Bitte auf unser Konto 12345 bei der Musterbank"), None);
        assert_eq!((country(" at "), country(""), country("Austria"), country("A1")), (Some("AT".into()), Some("".into()), None, None));
        assert_eq!((vat_country("ATU12345678"), vat_country("el123"), vat_country("12/345/67890")), (Some("AT".into()), Some("GR".into()), None));
    }

    /// The files themselves were checked with the KoSIT validator (XRechnung 3.0.2); this guards
    /// what feeds them.
    #[tokio::test]
    async fn invoice_becomes_an_e_invoice_once_the_details_are_there() {
        let app = crate::test_app().await;
        sqlx::query("INSERT INTO users (email, name, password_hash, company, address) VALUES ('kim@x.de', 'Kim', 'x', 'Muster & Söhne', 'Weg 1\n10115 Berlin'), ('ole@x.de', 'Ole', 'x', '', 'Weg 2')")
            .execute(&app.db).await.unwrap();
        let id = billing::manual_invoice(&app, 1, "Setup <Mail>", 999, "2026-01-01").await.unwrap();
        let make = |id: i64| {
            let app = app.clone();
            async move {
                let s = crate::settings::load(&app.db).await.unwrap();
                let invoice = web::client::invoice_any(&app, &s, id).await.unwrap().unwrap();
                (xml(&app, &s, &invoice, "en".into()).await.unwrap(), crate::mail::attachments(&app, &s, Some(id)).await.len())
            }
        };
        let (missing, files) = make(id).await;
        assert_eq!((missing.unwrap_err().len(), files), (4, 1), "address, tax number, phone and email of the company; the mail carries the PDF alone");

        sqlx::query("UPDATE users SET buyer_reference = '04011000-1234512345-06', country = 'CH' WHERE id = 1").execute(&app.db).await.unwrap();
        sqlx::query("INSERT INTO settings VALUES ('company_address', 'Serverweg 1\n50667 Köln'), ('tax_id', 'DE123456789'), ('company_phone', '0221 1'), ('admin_email', 'team@x.de'), ('bank_details', 'IBAN DE89 3704 0044 0532 0130 00')")
            .execute(&app.db).await.unwrap();
        let (made, files) = make(id).await;
        let (name, file) = made.unwrap();
        assert_eq!((name.as_str(), files), ("RE-00001.xml", 2), "a company gets PDF and e-invoice");
        for part in [
            "<cbc:ID>RE-00001</cbc:ID>", "<cbc:InvoiceTypeCode>380<", "<cbc:BuyerReference>04011000-1234512345-06<", "<cbc:IdentificationCode>CH<", "Muster &amp; Söhne", "Setup &lt;Mail&gt;", "<cbc:PostalZone>10115<", "<cbc:CityName>Köln<",
            "<cbc:ID>DE89370400440532013000</cbc:ID>", "<cbc:PaymentMeansCode>58<", "<cbc:ID>S</cbc:ID>", "<cbc:Percent>19<",
            "<cbc:TaxExclusiveAmount currencyID=\"EUR\">8.39<", "<cbc:TaxAmount currencyID=\"EUR\">1.60<", "<cbc:PayableAmount currencyID=\"EUR\">9.99<", "<cbc:ActualDeliveryDate>",
        ] {
            assert!(file.contains(part), "{part} is missing in:\n{file}");
        }
        assert!(file.starts_with("<?xml") && !file.contains("PartyIdentification"));

        // Paid: nothing left to pay. Its cancellation document refers to it, with negated amounts.
        billing::mark_paid(&app, id, "bank", None).await.unwrap();
        assert!(make(id).await.0.unwrap().1.contains("<cbc:PayableAmount currencyID=\"EUR\">0.00<"));
        // A paid invoice keeps the reference and country it was issued with.
        sqlx::query("UPDATE users SET buyer_reference = 'new', country = 'FR' WHERE id = 1").execute(&app.db).await.unwrap();
        sqlx::query("UPDATE settings SET value = '0999 new' WHERE key = 'company_phone'").execute(&app.db).await.unwrap();
        let file = make(id).await.0.unwrap().1;
        assert!(file.contains("<cbc:BuyerReference>04011000-1234512345-06<") && file.contains("<cbc:IdentificationCode>CH<") && !file.contains(">FR<") && !file.contains("0999 new"));
        let second = billing::manual_invoice(&app, 1, "Setup", 999, "2026-01-01").await.unwrap();
        billing::cancel_invoice(&app, second, None).await.unwrap();
        let cancellation: i64 = sqlx::query_scalar("SELECT id FROM invoices WHERE cancels = ?").bind(second).fetch_one(&app.db).await.unwrap();
        let file = make(cancellation).await.0.unwrap().1;
        for part in ["<cbc:InvoiceTypeCode>384<", "<cac:InvoiceDocumentReference><cbc:ID>RE-00002<", "<cbc:InvoicedQuantity unitCode=\"C62\">-1<", "<cbc:PayableAmount currencyID=\"EUR\">-9.99<", "<cbc:PriceAmount currencyID=\"EUR\">8.39<"] {
            assert!(file.contains(part), "{part} is missing in:\n{file}");
        }
        // A private person's mail carries the PDF only, and without a usable address there is no e-invoice.
        let private = billing::manual_invoice(&app, 2, "Setup", 500, "2026-01-01").await.unwrap();
        let (missing, files) = make(private).await;
        assert_eq!((missing.unwrap_err().len(), files), (1, 1));
    }

    #[test]
    fn line_amounts_add_up() {
        // 3 x 9.99 gross at 19 %: 8.39 net each is 25.17, the invoice's net amount is 25.18.
        assert_eq!(line_nets(&[999, 999, 999], 1900, 2518), [839, 839, 2518 - 2 * 839]);
        assert_eq!(line_nets(&[1190, -119], 1900, 900), [1000, -100]);
        assert_eq!(line_nets(&[500], 0, 500), [500]);
        assert_eq!((amount(5), amount(-123456), amount(0)), ("0.05".into(), "-1234.56".into(), "0.00".into()));
        assert_eq!(clean("a\u{c}b\nc\r"), "ab\nc");
    }
}
