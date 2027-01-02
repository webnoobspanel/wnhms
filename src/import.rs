//! Moving in from another system: clients and their running services from CSV files
//! (`webnoobs import clients file.csv`, `webnoobs import services file.csv`). Nothing is invoiced
//! and no module is called; the services simply renew here from their next due date on.

use crate::{parse_cents, App};
use anyhow::{anyhow, bail, Context, Result};

/// Splits CSV text into rows of fields. A quoted field may hold the separator, line breaks and,
/// doubled, the quote itself. Empty lines are dropped.
fn parse_csv(text: &str, separator: char) -> Vec<Vec<String>> {
    let (mut rows, mut row, mut field, mut quoted) = (vec![], vec![], String::new(), false);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                field.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            c if c == separator && !quoted => row.push(std::mem::take(&mut field)),
            '\n' if !quoted => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            '\r' if !quoted => {}
            c => field.push(c),
        }
    }
    row.push(field);
    rows.push(row);
    rows.retain(|row: &Vec<String>| row.iter().any(|field| !field.trim().is_empty()));
    rows
}

/// A CSV file with a header line; fields are looked up by column name.
struct Table {
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
}

impl Table {
    fn read(text: &str, required: &[&str]) -> Result<Self> {
        let text = text.trim_start_matches('\u{feff}');
        // Spreadsheets in German write semicolons.
        let header = text.lines().next().unwrap_or_default();
        let separator = if header.contains(';') && !header.contains(',') { ';' } else { ',' };
        let mut rows = parse_csv(text, separator);
        if rows.is_empty() {
            bail!("the file is empty");
        }
        let columns: Vec<String> = rows.remove(0).iter().map(|c| c.trim().to_lowercase()).collect();
        for name in required {
            if !columns.iter().any(|c| c == name) {
                bail!("the first line must name the columns; \"{name}\" is missing (found: {})", columns.join(", "));
            }
        }
        Ok(Self { columns, rows })
    }

    /// The field of `row` in the column `name`, trimmed; "" if the file has no such column.
    /// Our own downloads put an apostrophe before text a spreadsheet would run as a formula;
    /// it comes off again here, so a list that moves arrives as it left.
    fn get<'a>(&self, row: &'a [String], name: &str) -> &'a str {
        let field = self.columns.iter().position(|c| c == name).and_then(|at| row.get(at)).map_or("", |field| field.trim());
        field.strip_prefix('\'').filter(|rest| rest.starts_with(['=', '+', '-', '@'])).unwrap_or(field)
    }
}

/// Imports `kind` ("clients" or "services") from CSV text. All of the file or nothing: a line that
/// cannot be imported stops it with that line's number. What is already there is skipped, so a
/// corrected file can simply be imported again. Returns a sentence about what happened.
pub async fn run(app: &App, kind: &str, text: &str) -> Result<String> {
    let mut tx = app.tx().await?;
    let (mut added, mut skipped) = (0, 0);
    match kind {
        "clients" => {
            let table = Table::read(text, &["email", "name"])?;
            for (n, row) in table.rows.iter().enumerate() {
                let (email, name) = (table.get(row, "email"), table.get(row, "name"));
                if !crate::web::email_ok(email) || !crate::web::name_ok(name) {
                    bail!("line {}: a client needs a name and an email address", n + 2);
                }
                if !crate::web::details_ok(table.get(row, "company"), table.get(row, "address"), table.get(row, "vat_id")) {
                    bail!("line {}: company, address or VAT ID are too long or have characters that are not allowed", n + 2);
                }
                // No password: the client sets one through "forgot password", which also proves
                // the address is theirs. The hash is no valid one, so it matches nothing.
                let done = sqlx::query(
                    "INSERT INTO users (email, name, company, address, vat_id, lang, country, password_hash, email_verified)
                     VALUES (?, ?, ?, ?, ?, ?, ?, 'imported', 1) ON CONFLICT (email) DO NOTHING",
                )
                .bind(email)
                .bind(name)
                .bind(table.get(row, "company"))
                .bind(table.get(row, "address"))
                .bind(table.get(row, "vat_id"))
                .bind(Some(table.get(row, "lang")).filter(|l| crate::i18n::supported(l)).unwrap_or_default())
                .bind(crate::einvoice::country(table.get(row, "country")).with_context(|| format!("line {}: the country must be a two-letter code such as AT", n + 2))?)
                .execute(&mut *tx)
                .await?;
                if done.rows_affected() == 1 { added += 1 } else { skipped += 1 }
            }
        }
        "services" => {
            let table = Table::read(text, &["email", "product", "next_due"])?;
            // Two lines alike are two services (two servers of one kind): a line is only "already
            // there" when as many such services exist as the file has named so far.
            let mut alike = std::collections::HashMap::new();
            for (n, row) in table.rows.iter().enumerate() {
                let line = n + 2;
                let (email, product, label, due) = (table.get(row, "email"), table.get(row, "product"), table.get(row, "label"), table.get(row, "next_due"));
                if label.chars().count() > 253 || label.chars().any(char::is_control) {
                    bail!("line {line}: the label is one line of at most 253 characters");
                }
                let user: i64 = sqlx::query_scalar("SELECT id FROM users WHERE email = ?")
                    .bind(email)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or_else(|| anyhow!("line {line}: there is no client {email}; import the clients first"))?;
                let (product_id, list_price, cycle): (i64, i64, String) = sqlx::query_as("SELECT id, price_cents, cycle FROM products WHERE name = ? ORDER BY active DESC, id LIMIT 1")
                    .bind(product)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or_else(|| anyhow!("line {line}: there is no product named \"{product}\"; create it first"))?;
                let price = match table.get(row, "price") {
                    "" => list_price,
                    price => parse_cents(price).with_context(|| format!("line {line}: \"{price}\" is no price (write it like 9.99)"))?,
                };
                // One-time products have no due date; everything else needs a real one.
                let due = if cycle == "once" { None } else { Some(due) };
                let valid: bool = sqlx::query_scalar("SELECT ?1 IS NULL OR date(?1) = ?1").bind(due).fetch_one(&mut *tx).await?;
                if !valid {
                    bail!("line {line}: next_due must be a date like 2027-03-31");
                }
                let done = sqlx::query(
                    "INSERT INTO services (user_id, product_id, price_cents, label, status, next_due, module)
                     SELECT ?1, ?2, ?3, ?4, 'active', ?5, (SELECT module FROM products WHERE id = ?2)
                     WHERE (SELECT count(*) FROM services WHERE user_id = ?1 AND product_id = ?2 AND label = ?4 AND status != 'cancelled') < ?6",
                )
                .bind(user)
                .bind(product_id)
                .bind(price)
                .bind(label)
                .bind(due)
                .bind({
                    let seen: &mut i64 = alike.entry((user, product_id, label.to_owned())).or_default();
                    *seen += 1;
                    *seen
                })
                .execute(&mut *tx)
                .await?;
                if done.rows_affected() == 1 { added += 1 } else { skipped += 1 }
            }
        }
        _ => bail!("import what? clients or services"),
    }
    let report = format!("{kind}: {added} imported, {skipped} already there");
    crate::log(&mut *tx, None, &format!("Import {report}")).await?;
    tx.commit().await?;
    Ok(report)
}

/// The file's text. Excel on Windows saves "CSV" in the Windows code page, not in UTF-8.
// shortcut: anything that is not UTF-8 is read as Western European (Windows-1252, of which only
// the euro sign is mapped beyond Latin-1); ask for the encoding once files come from elsewhere.
pub fn decode(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| e.into_bytes().iter().map(|&b| if b == 0x80 { '€' } else { b as char }).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_fields_may_be_quoted() {
        let table = Table::read("name,company\n'=Kim,'s-Hertogenbosch BV\n", &["name"]).unwrap();
        assert_eq!((table.get(&table.rows[0], "name"), table.get(&table.rows[0], "company")), ("=Kim", "'s-Hertogenbosch BV"));
        let rows = parse_csv("a,\"b, \"\"c\"\"\nd\",e\r\n\r\n,x\n", ',');
        assert_eq!(rows, [vec!["a", "b, \"c\"\nd", "e"], vec!["", "x"]]);
        assert_eq!(parse_csv("a;b", ';'), [["a", "b"]]);
    }

    #[test]
    fn files_from_excel_keep_their_umlauts() {
        assert_eq!(decode("Müller;Straße".as_bytes().to_vec()), "Müller;Straße");
        assert_eq!(decode(b"M\xFCller;Stra\xDFe;5 \x80".to_vec()), "Müller;Straße;5 €");
    }

    #[tokio::test]
    async fn clients_and_services_move_in() {
        let app = crate::test_app().await;
        sqlx::query("INSERT INTO products (name, price_cents, cycle, module) VALUES ('Web S', 1190, 'monthly', 'manual'), ('Setup', 500, 'once', 'manual')")
            .execute(&app.db).await.unwrap();
        let clients = "\u{feff}Name;Email;Company;Address;Lang;Country\r\nKim Muster;kim@x.de;Kim GmbH;\"Weg 1\n12345 Ort\";de;at\r\nOle;ole@x.de;;;xx;\r\n";
        assert_eq!(run(&app, "clients", clients).await.unwrap(), "clients: 2 imported, 0 already there");
        assert_eq!(run(&app, "clients", clients).await.unwrap(), "clients: 0 imported, 2 already there");
        let kim: (String, String, String, bool) = sqlx::query_as("SELECT company, address, lang || country, email_verified FROM users WHERE email = 'KIM@x.de'").fetch_one(&app.db).await.unwrap();
        assert_eq!(kim, ("Kim GmbH".into(), "Weg 1\n12345 Ort".into(), "deAT".into(), true));
        assert!(!crate::auth::verify_password("imported", "imported"), "nobody logs in before setting a password");
        assert!(run(&app, "clients", "email,name\nnobody,X\n").await.unwrap_err().to_string().contains("line 2"));
        assert!(run(&app, "clients", "email,name\nok@x.de,Fine\nbad@x.de,\"Two\nlines\"\n").await.unwrap_err().to_string().contains("line 3"), "a name is one line");

        let services = "email,product,label,price,next_due\nkim@x.de,Web S,kim.de,\"9,90\",2027-03-31\nole@x.de,Web S,,,2027-01-15\nole@x.de,Setup,,,\n";
        assert_eq!(run(&app, "services", services).await.unwrap(), "services: 3 imported, 0 already there");
        assert_eq!(run(&app, "services", services).await.unwrap(), "services: 0 imported, 3 already there");
        let rows: Vec<(String, i64, Option<String>, String)> = sqlx::query_as("SELECT label, price_cents, next_due, status FROM services ORDER BY id").fetch_all(&app.db).await.unwrap();
        assert_eq!(rows[0], ("kim.de".into(), 990, Some("2027-03-31".into()), "active".into()));
        assert_eq!((rows[1].1, rows[2].2.as_deref()), (1190, None));
        // Two lines alike are two services, and the file can still be read a second time.
        let two = "email,product,next_due\nole@x.de,Web S,2027-01-15\nole@x.de,Web S,2027-02-15\n";
        assert_eq!(run(&app, "services", two).await.unwrap(), "services: 1 imported, 1 already there");
        assert_eq!(run(&app, "services", two).await.unwrap(), "services: 0 imported, 2 already there");
        // One bad line and nothing of the file is taken.
        let bad = "email,product,next_due\nkim@x.de,Web S,2027-04-01\nkim@x.de,Web S,31.03.2027\n";
        assert!(run(&app, "services", bad).await.unwrap_err().to_string().contains("line 3"));
        assert!(run(&app, "services", "email,product,next_due\nwho@x.de,Web S,2027-01-01").await.unwrap_err().to_string().contains("no client"));
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM services").fetch_one(&app.db).await.unwrap(), 4);
        // From here on they are billed like any other service.
        crate::billing::run(&app, "2027-01-02").await.unwrap();
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM invoices WHERE due_date = '2027-01-15'").fetch_one(&app.db).await.unwrap(), 1);
    }
}
