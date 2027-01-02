mod auth;
mod billing;
mod einvoice;
mod hooks;
mod i18n;
mod import;
mod mail;
mod pdf;
mod plugins;
mod sepa;
mod settings;
mod totp;
mod web;

use anyhow::{anyhow, bail, Result};
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::{env, str::FromStr, sync::Arc, time::Duration};

#[derive(Clone)]
pub struct App {
    pub db: SqlitePool,
    pub plugins: Arc<plugins::Plugins>,
    pub tpl: Arc<minijinja::Environment<'static>>,
    /// Public origin, e.g. `https://billing.example.com`. Used for links, the CSRF check and the cookie Secure flag.
    pub base_url: Arc<str>,
}

impl App {
    /// Starts a transaction that holds the write lock from its first statement. SQLite's default
    /// takes it at the first write, and then fails ("database is locked") instead of waiting if
    /// another connection has written since the transaction's first read.
    pub async fn tx(&self) -> sqlx::Result<sqlx::Transaction<'static, sqlx::Sqlite>> {
        self.db.begin_with("BEGIN IMMEDIATE").await
    }
}

/// "9", "9,5" or "9.99" -> 900, 950, 999. Rejects anything else rather than guessing, and
/// anything above a billion: no price is that high, and sums and VAT of such numbers overflow.
pub fn parse_cents(s: &str) -> Option<i64> {
    let (whole, frac) = s.trim().split_once([',', '.']).unwrap_or((s.trim(), "0"));
    let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    if !digits(whole) || !digits(frac) || frac.len() > 2 {
        return None;
    }
    let cents = whole.parse::<i64>().ok()?.checked_mul(100)?.checked_add(format!("{frac:0<2}").parse().ok()?)?;
    (cents <= 100_000_000_000).then_some(cents)
}

/// Writes a line to the activity log shown on /admin/log. `actor` None means the system did it.
/// The text is stored as written, in the install's default language (`logf`).
pub async fn log(ex: impl sqlx::SqliteExecutor<'_>, actor: Option<i64>, text: &str) -> Result<()> {
    sqlx::query("INSERT INTO activity (user_id, text) VALUES (?, ?)").bind(actor).bind(text).execute(ex).await?;
    Ok(())
}

/// Builds a log line in the install's default language.
pub fn logf(key: &str, args: &[&str]) -> String {
    i18n::tf(&i18n::default(), key, args)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256_hex(input: &str) -> String {
    hex(&Sha256::digest(input.as_bytes()))
}

/// 256 bits from the OS, hex encoded. For session and reset tokens.
pub fn random_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow!("no randomness: {e}"))?;
    Ok(hex(&bytes))
}

pub async fn connect(url: &str, max_connections: u32) -> Result<SqlitePool> {
    let opts = SqliteConnectOptions::from_str(url)?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal);
    // The file as SQLite understands the address ("sqlite:x.db" and "%20" are valid too), not as we would cut it.
    let file = opts.get_filename().to_string_lossy().into_owned();
    let db = SqlitePoolOptions::new().max_connections(max_connections).connect_with(opts).await?;
    private(&file);
    sqlx::migrate!().run(&db).await?;
    Ok(db)
}

/// Makes a database file readable for its owner only. It holds every client's data and the
/// secrets of the hosting servers; SQLite creates files readable for all, and on a server that
/// also hosts sites, every hosting account could download it by SFTP.
fn private(path: &str) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // The journal files take their mode from the database when SQLite creates them; these are there already.
        for file in [path.to_owned(), format!("{path}-wal"), format!("{path}-shm")] {
            let _ = std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// A consistent copy of the database. The copy is the owner's alone from its first byte: it is
/// made empty and private first (SQLite fills an empty file), since writing it can take a while.
async fn backup(db: &SqlitePool, file: &str) -> Result<()> {
    if !std::path::Path::new(file).exists() {
        std::fs::File::create(file).map_err(|e| anyhow!("cannot write {file}: {e}"))?;
    }
    private(file);
    sqlx::query("VACUUM INTO ?").bind(file).execute(db).await?;
    Ok(())
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn database_and_backup_are_for_the_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("webnoobs-private-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (file, copy) = (dir.join("a.db"), dir.join("copy.db"));
    let db = connect(&format!("sqlite://{}", file.display()), 1).await.unwrap();
    backup(&db, copy.to_str().unwrap()).await.unwrap();
    assert!(backup(&db, copy.to_str().unwrap()).await.is_err(), "an existing backup is not overwritten");
    // The short form of the address names the same kind of file.
    let short = dir.join("b.db");
    connect(&format!("sqlite:{}", short.display()), 1).await.unwrap();
    for path in [&file, &copy, &short] {
        assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600, "{}", path.display());
    }
    std::fs::remove_dir_all(dir).unwrap();
}

fn var(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.into())
}

/// The folder of a theme, if the name is a plain one and the folder exists (THEME_DIR, default `themes/`).
pub fn theme_dir(theme: &str) -> Option<std::path::PathBuf> {
    let plain = !theme.is_empty() && theme.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b));
    Some(std::path::Path::new(&var("THEME_DIR", "themes")).join(theme)).filter(|dir| plain && dir.is_dir())
}

/// The themes there are, by name.
pub fn themes() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(var("THEME_DIR", "themes"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| theme_dir(name).is_some())
        .collect();
    names.sort();
    names
}

impl App {
    /// A template in the look the admin chose (setting `theme`).
    pub fn template(&self, s: &settings::Settings, name: &str) -> Result<minijinja::Template<'_, '_>, minijinja::Error> {
        match s["theme"].trim() {
            "" => self.tpl.get_template(name),
            theme => self.tpl.get_template(&format!("t/{theme}/{name}")),
        }
    }
}

fn templates() -> minijinja::Environment<'static> {
    let mut tpl = minijinja::Environment::new();
    // In the PDF's markup every line starts with a marker, so a value must never begin a line of
    // its own: a client's name with a line break in it could otherwise print a heading or a
    // made-up "paid" line on their invoice.
    tpl.set_formatter(|out, state, value| {
        // A lone tab is the template's own column mark (`{{ "\t" }}`) and stays.
        if state.name().ends_with(".pdf.txt") && value.as_str() != Some("\t") {
            let text: String = value.to_string().chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
            return out.write_str(&text).map_err(|_| minijinja::Error::new(minijinja::ErrorKind::WriteFailure, "could not write"));
        }
        minijinja::escape_formatter(out, state, value)
    });
    // A theme's templates go by "t/<theme>/<file>": the theme's own file if it has one, else the
    // built-in one. What such a template extends or includes is looked up the same way, so a theme
    // overrides only what it wants to change. "default/<file>" is always the built-in one.
    let builtin = minijinja::path_loader(var("TEMPLATE_DIR", "templates"));
    tpl.set_loader(move |name| {
        if let Some((theme, file)) = name.strip_prefix("t/").and_then(|rest| rest.split_once('/')) {
            if let Some(dir) = theme_dir(theme)
                && let Some(source) = minijinja::path_loader(dir.join("templates"))(file)?
            {
                return Ok(Some(source));
            }
            return builtin(file);
        }
        builtin(name.strip_prefix("default/").unwrap_or(name))
    });
    tpl.set_path_join_callback(|name, parent| match parent.strip_prefix("t/").and_then(|rest| rest.split_once('/')) {
        Some((theme, _)) if !name.starts_with("default/") => format!("t/{theme}/{name}").into(),
        _ => name.into(),
    });
    // All of these use the language of the request (or mail) being rendered; see i18n.rs.
    tpl.add_filter("money", |cents: i64| i18n::money(&i18n::current(), cents));
    tpl.add_filter("date", |value: String| i18n::date(&i18n::current(), &value));
    tpl.add_filter("label", |value: String| i18n::tr(&value));
    tpl.add_function("failing_jobs", || minijinja::Value::from_pairs(FAILING.lock().unwrap().clone()));
    tpl.add_function("_", |key: String, args: minijinja::value::Rest<minijinja::Value>| {
        let args: Vec<String> = args.0.iter().map(|a| a.to_string()).collect();
        i18n::trf(&key, &args.iter().map(String::as_str).collect::<Vec<_>>())
    });
    tpl
}

#[cfg(test)]
pub async fn test_app() -> App {
    App {
        db: connect("sqlite::memory:", 1).await.unwrap(),
        plugins: Arc::new(plugins::Plugins::builtin()),
        tpl: Arc::new(templates()),
        base_url: "http://test".into(),
    }
}

/// The background jobs whose last run failed, with the error; the admin overview shows them.
// shortcut: kept in memory, so empty after a restart until the job has run again (within its interval); store it when that matters.
type Failing = std::sync::Mutex<std::collections::BTreeMap<&'static str, String>>;
static FAILING: Failing = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// What `GET /health` answers: "ok", or the jobs that fail, so that an uptime monitor looking
/// for "ok" raises the alarm. Only their names: the page is public.
pub fn health() -> String {
    health_line(&FAILING)
}

fn health_line(failing: &Failing) -> String {
    let failing = failing.lock().unwrap();
    if failing.is_empty() { "ok".into() } else { format!("failing: {}", failing.keys().copied().collect::<Vec<_>>().join(", ")) }
}

/// Puts a job's failure into the activity log, where an admin sees it; the console alone is read
/// by nobody. Once per distinct error, not on every tick, and once when the job works again.
async fn note_job(db: &sqlx::SqlitePool, failing: &Failing, name: &'static str, result: Result<()>, last: &mut String) {
    let now = result.err().map(|e| format!("{e:#}").chars().take(300).collect::<String>()).unwrap_or_default();
    if now != *last {
        #[rustfmt::skip] // the i18n test needs each key right behind the opening parenthesis
        let line = if now.is_empty() { logf("Background job {} works again", &[name]) } else { logf("Background job {} failed: {}", &[name, &now]) };
        if let Err(e) = log(db, None, &line).await {
            eprintln!("{name}: {line} (not logged: {e:#})");
        }
        let mut failing = failing.lock().unwrap();
        if now.is_empty() { failing.remove(name) } else { failing.insert(name, now.clone()) };
        *last = now;
    }
}

/// Runs `job` forever, every `secs` seconds, logging failures.
fn every<F, Fut>(secs: u64, name: &'static str, app: App, job: F)
where
    F: Fn(App) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<()>> + Send,
{
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(secs));
        let mut last = String::new();
        loop {
            tick.tick().await;
            let result = job(app.clone()).await;
            if let Err(e) = &result {
                eprintln!("{name} failed: {e:#}");
            }
            note_job(&app.db, &FAILING, name, result, &mut last).await;
        }
    });
}

#[tokio::main]
async fn main() -> Result<()> {
    let bind = var("BIND", "127.0.0.1:8080");
    let app = App {
        db: connect(&var("DATABASE_URL", "sqlite://webnoobs.db"), 5).await?,
        plugins: Arc::new(plugins::Plugins::builtin()),
        tpl: Arc::new(templates()),
        base_url: var("BASE_URL", &format!("http://{bind}")).trim_end_matches('/').into(),
    };

    i18n::set_theme(theme_dir(settings::load(&app.db).await?["theme"].trim()));

    let args: Vec<String> = env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => {}
        ["cron"] => {
            billing::run(&app, &billing::today(&app.db).await?).await?;
            hooks::deliver(&app).await?;
            return mail::send_pending(&app).await;
        }
        ["admin", email] => {
            let n = sqlx::query("UPDATE users SET is_admin = 1 WHERE email = ?")
                .bind(email)
                .execute(&app.db)
                .await?
                .rows_affected();
            if n == 0 {
                bail!("no user with email {email}; register first");
            }
            println!("{email} is now admin");
            return Ok(());
        }
        // A consistent copy of the database while the server keeps running.
        ["backup", file] => {
            backup(&app.db, file).await?;
            println!("backup written to {file}");
            return Ok(());
        }
        // Moving in from another system; see import.rs.
        ["import", kind, file] => {
            let text = import::decode(std::fs::read(file).map_err(|e| anyhow!("{file}: {e}"))?);
            println!("{}", import::run(&app, kind, &text).await?);
            return Ok(());
        }
        // For someone who lost their authenticator app.
        ["no-2fa", email] => {
            let n = sqlx::query("UPDATE users SET totp_secret = '', totp_pending = '' WHERE email = ?")
                .bind(email)
                .execute(&app.db)
                .await?
                .rows_affected();
            if n == 0 {
                bail!("no user with email {email}");
            }
            println!("two-factor login is off for {email}");
            return Ok(());
        }
        _ => bail!("usage: webnoobs [cron | admin <email> | no-2fa <email> | backup <file> | import clients|services <file.csv>]"),
    }

    every(3600, "billing run", app.clone(), |app| async move {
        billing::run(&app, &billing::today(&app.db).await?).await
    });
    every(30, "mail queue", app.clone(), |app| async move { mail::send_pending(&app).await });
    every(15, "event hook", app.clone(), |app| async move { hooks::deliver(&app).await });

    let listener = tokio::net::TcpListener::bind(&bind).await?;
    println!("webnoobs listening on {}", app.base_url);
    axum::serve(listener, web::router(app)).await?;
    Ok(())
}

#[test]
fn parses_prices() {
    assert_eq!(parse_cents("9"), Some(900));
    assert_eq!(parse_cents(" 9,5 "), Some(950));
    assert_eq!(parse_cents("9.99"), Some(999));
    assert_eq!(parse_cents("0,05"), Some(5));
    assert_eq!((parse_cents("1000000000"), parse_cents("1000000000.01"), parse_cents("92233720368547758.07")), (Some(100_000_000_000), None, None));
    for bad in ["", "-1", "9,999", "9.", "1e3", "1.000,00", "abc"] {
        assert_eq!(parse_cents(bad), None, "{bad}");
    }
}

#[tokio::test]
async fn a_failing_job_is_in_the_activity_log_once() {
    // Its own list of failing jobs, so that tests running beside this one see none.
    let (app, failing, mut last) = (test_app().await, Failing::default(), String::new());
    for result in [Ok(()), Err(anyhow::anyhow!("disk full")), Err(anyhow::anyhow!("disk full")), Ok(()), Ok(()), Err(anyhow::anyhow!("no route"))] {
        note_job(&app.db, &failing, "mail queue", result, &mut last).await;
    }
    let lines: Vec<String> = sqlx::query_scalar("SELECT text FROM activity ORDER BY id").fetch_all(&app.db).await.unwrap();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines[0].contains("mail queue") && lines[0].contains("disk full") && !lines[1].contains("disk full") && lines[2].contains("no route"), "{lines:?}");
    // What the admin overview and the health check get.
    assert_eq!(*failing.lock().unwrap(), [("mail queue", "no route".to_string())].into());
    assert_eq!(health_line(&failing), "failing: mail queue");
    note_job(&app.db, &failing, "mail queue", Ok(()), &mut last).await;
    assert_eq!(health_line(&failing), "ok");
}
