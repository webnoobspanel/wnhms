//! Translations. English text is the key: templates say `{{ _("Invoices") }}`, Rust says
//! `tr("Invoices")`, and `locales/<lang>.json` maps the English text to the translation.
//! A missing entry falls back to English, so a new language can be added bit by bit.
//!
//! A variant such as `de-du` (German, informal address) holds only the texts that differ and
//! takes the rest from its base language `de`.
//!
//! The language of the current request lives in a task-local set by the web guard, so handlers
//! don't have to pass it around. Code outside a request (billing run, mails) names it explicitly.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::OnceLock;

pub const SOURCE: &str = "en";

type Catalog = HashMap<String, String>;

fn catalogs() -> &'static BTreeMap<String, Catalog> {
    static CATALOGS: OnceLock<BTreeMap<String, Catalog>> = OnceLock::new();
    CATALOGS.get_or_init(|| read_catalogs(std::path::Path::new(&std::env::var("LOCALE_DIR").unwrap_or_else(|_| "locales".into()))))
}

/// The chosen theme's own wording: `<theme>/locales/<lang>.json` with the texts it changes
/// (`en.json` rewords the English ones). The theme is one for the whole site, hence a global.
static THEME: std::sync::RwLock<BTreeMap<String, Catalog>> = std::sync::RwLock::new(BTreeMap::new());

/// Called at start and whenever the settings change.
pub fn set_theme(dir: Option<std::path::PathBuf>) {
    *THEME.write().unwrap_or_else(|e| e.into_inner()) = dir.map(|dir| read_catalogs(&dir.join("locales"))).unwrap_or_default();
}

fn read_catalogs(dir: &std::path::Path) -> BTreeMap<String, Catalog> {
    {
        let mut all = BTreeMap::new();
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let (Some(lang), Some("json")) = (path.file_stem().and_then(|s| s.to_str()), path.extension().and_then(|e| e.to_str()))
            else {
                continue;
            };
            match std::fs::read_to_string(&path).map_err(|e| e.to_string()).and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string())) {
                Ok(catalog) => {
                    all.insert(lang.to_ascii_lowercase(), catalog);
                }
                Err(e) => eprintln!("ignoring {}: {e}", path.display()),
            }
        }
        all
    }
}

/// `(code, name)` of every available language, English first.
pub fn languages() -> Vec<(String, String)> {
    std::iter::once((SOURCE.to_owned(), "English".to_owned()))
        .chain(catalogs().iter().filter(|(code, _)| *code != SOURCE).map(|(code, c)| (code.clone(), c.get("_language").unwrap_or(code).clone())))
        .collect()
}

pub fn supported(lang: &str) -> bool {
    lang == SOURCE || catalogs().contains_key(lang)
}

/// The language for mails to addresses without an account, log lines, and visitors whose browser
/// asks for nothing we have. Set with DEFAULT_LANG.
pub fn default() -> String {
    std::env::var("DEFAULT_LANG").ok().map(|l| l.to_ascii_lowercase()).filter(|l| supported(l)).unwrap_or_else(|| SOURCE.into())
}

/// "de-du" -> "de": the language a variant builds on (and formats numbers and dates like).
pub fn base(lang: &str) -> &str {
    lang.split('-').next().unwrap_or(lang)
}

pub fn t(lang: &str, key: &str) -> String {
    let theme = THEME.read().unwrap_or_else(|e| e.into_inner());
    let themed = |lang: &str| theme.get(lang).and_then(|c| c.get(key));
    let find = |lang: &str| catalogs().get(lang).and_then(|c| c.get(key));
    // The theme's wording first, then ours; a text nobody translated is shown in English.
    themed(lang).or_else(|| themed(base(lang))).or_else(|| find(lang)).or_else(|| find(base(lang))).or_else(|| themed(SOURCE)).cloned().unwrap_or_else(|| key.to_owned())
}

/// Translates and fills each `{}` with the next argument.
pub fn tf(lang: &str, key: &str, args: &[&str]) -> String {
    let text = t(lang, key);
    let mut parts = text.split("{}");
    let mut out = parts.next().unwrap_or_default().to_owned();
    for (i, part) in parts.enumerate() {
        out.push_str(args.get(i).copied().unwrap_or("{}"));
        out.push_str(part);
    }
    out
}

tokio::task_local! {
    static LANG: String;
}

/// Runs a request with its language set.
pub async fn scope<F: Future>(lang: String, f: F) -> F::Output {
    LANG.scope(lang, f).await
}

pub fn sync_scope<R>(lang: String, f: impl FnOnce() -> R) -> R {
    LANG.sync_scope(lang, f)
}

/// Language of the request being handled; the default outside of one.
pub fn current() -> String {
    LANG.try_with(Clone::clone).unwrap_or_else(|_| default())
}

/// Translates into the current request's language.
pub fn tr(key: &str) -> String {
    t(&current(), key)
}

pub fn trf(key: &str, args: &[&str]) -> String {
    tf(&current(), key, args)
}

/// Picks the language for a request: the visitor's explicit choice (cookie), else the first
/// language of their browser's Accept-Language that we have, else the default.
pub fn pick(cookie: Option<&str>, accept_language: Option<&str>) -> String {
    pick_with(&default(), cookie, accept_language)
}

fn pick_with(default: &str, cookie: Option<&str>, accept_language: Option<&str>) -> String {
    let primary = |tag: &str| base(tag.split(';').next().unwrap_or_default().trim()).to_ascii_lowercase();
    // Browsers ask for "de", never for our variants: if the site's default is a variant of what
    // the browser asks for (DEFAULT_LANG=de-du), the visitor gets that variant.
    let from_browser = |tag: &str| {
        let lang = primary(tag);
        if base(default) == lang { Some(default.to_owned()) } else { Some(lang).filter(|l| supported(l)) }
    };
    cookie
        .map(|c| c.trim().to_ascii_lowercase())
        .filter(|l| supported(l))
        .or_else(|| accept_language?.split(',').find_map(from_browser))
        .unwrap_or_else(|| default.to_owned())
}

/// 1234 -> "12,34 €" (de) or "€12.34".
// shortcut: single currency (EUR); add a currency column on invoices before selling in another one.
pub fn money(lang: &str, cents: i64) -> String {
    // Sign apart: -150 is "-1,50", not "-1,-50" (cancellation documents are negative).
    let (sign, abs) = (if cents < 0 { "-" } else { "" }, cents.unsigned_abs());
    match base(lang) {
        "de" => format!("{sign}{},{:02} €", abs / 100, abs % 100),
        _ => format!("{sign}€{}.{:02}", abs / 100, abs % 100),
    }
}

/// "2027-01-30 14:05:09" -> "30.01.2027 14:05" (de) or "2027-01-30 14:05". Other text passes through.
// shortcut: times are shown in UTC; add a timezone setting when someone asks.
pub fn date(lang: &str, value: &str) -> String {
    let b = value.as_bytes();
    let digits = |r: std::ops::Range<usize>| b.get(r).is_some_and(|s| s.iter().all(u8::is_ascii_digit));
    if !(digits(0..4) && digits(5..7) && digits(8..10) && b[4] == b'-' && b[7] == b'-') {
        return value.to_owned();
    }
    let day = match base(lang) {
        "de" => format!("{}.{}.{}", &value[8..10], &value[5..7], &value[0..4]),
        _ => value[0..10].to_owned(),
    };
    match value.get(11..16) {
        Some(time) if digits(11..13) && digits(14..16) => format!("{day} {time}"),
        _ => day,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_language() {
        assert_eq!(pick(None, Some("de-DE,de;q=0.9,en;q=0.8")), "de");
        assert_eq!(pick(None, Some("fr-FR,fr;q=0.9,de;q=0.5")), "de", "first one we have");
        assert_eq!(pick(Some("en"), Some("de")), "en", "explicit choice wins");
        assert_eq!(pick(Some("xx"), Some("de")), "de", "unknown cookie is ignored");
        assert_eq!(pick(None, Some("fr")), default());
        assert_eq!(pick(None, None), default());

        // Variants: chosen explicitly, or served to German browsers when the site's default is one.
        assert_eq!(pick(Some("de-du"), Some("en")), "de-du");
        assert_eq!(pick_with("de-du", None, Some("de-DE,de;q=0.9")), "de-du");
        assert_eq!(pick_with("de-du", Some("de"), Some("de")), "de", "the visitor can still choose the formal one");
        assert_eq!(pick_with("de-du", None, Some("en-GB")), "en");
        assert_eq!(pick_with("de-du", None, Some("fr")), "de-du");
    }

    /// A translation with a placeholder too few drops a value (an amount, a name) without any error.
    #[test]
    fn translations_keep_every_placeholder() {
        for (language, catalog) in catalogs() {
            for (english, translated) in catalog {
                assert_eq!(english.matches("{}").count(), translated.matches("{}").count(), "{language}: {english}");
                assert!(!translated.trim().is_empty(), "{language}: {english}");
            }
        }
    }

    /// The same for mails: a translated mail names the same values as the English one, so that
    /// none goes out without its amount, link or date.
    #[test]
    fn translated_mails_use_the_values_of_the_english_ones() {
        let values = |path: &std::path::Path| -> std::collections::BTreeSet<String> {
            let text = std::fs::read_to_string(path).unwrap();
            text.split("{{").skip(1).map(|rest| rest.trim_start().chars().take_while(|c| c.is_alphanumeric() || "._".contains(*c)).collect()).collect()
        };
        let mut compared = 0;
        for language in std::fs::read_dir("templates/mail").unwrap().map(|dir| dir.unwrap().path()).filter(|dir| !dir.ends_with("en")) {
            // A mail a language does not have falls back to the next one; only those it has are compared.
            for mail in std::fs::read_dir(&language).unwrap().map(|file| file.unwrap().path()) {
                let english = std::path::Path::new("templates/mail/en").join(mail.file_name().unwrap());
                assert_eq!(values(&mail), values(&english), "{}", mail.display());
                compared += 1;
            }
        }
        assert!(compared > 10, "the mail templates were not found");
    }

    #[test]
    fn translates_with_fallback_and_arguments() {
        assert_eq!(t("de", "Invoices"), "Rechnungen");
        assert_eq!(t("de", "a text nobody translated"), "a text nobody translated");
        assert_eq!(t("xx", "Invoices"), "Invoices");
        assert_eq!(t("de-du", "You have no services yet."), "Du hast noch keine Dienste.");
        assert_eq!(t("de-du", "Invoices"), "Rechnungen", "variants take the rest from their base language");
        assert_eq!((money("de-du", 1234), date("de-du", "2027-01-30")), ("12,34 €".into(), "30.01.2027".into()));
        assert_eq!(tf("en", "{} of {}", &["1", "2"]), "1 of 2");
        assert_eq!(tf("en", "{} of {}", &["1"]), "1 of {}");
    }

    /// A mail without an informal version falls back to the formal one, which is right only
    /// while that text addresses nobody as "Sie".
    #[test]
    fn formal_mails_have_an_informal_version() {
        for entry in std::fs::read_dir("templates/mail/de").unwrap().flatten() {
            let text = std::fs::read_to_string(entry.path()).unwrap();
            // shortcut: a sentence that starts with "Sie" for a thing counts as formal too; reword it or add the file.
            let formal = text.split(|c: char| !c.is_alphabetic()).any(|word| word == "Sie" || word == "Ihnen" || word.starts_with("Ihr"));
            let informal = std::path::Path::new("templates/mail/de-du").join(entry.file_name());
            assert!(!formal || informal.exists(), "{} says Sie, but {} is missing", entry.path().display(), informal.display());
        }
    }

    #[test]
    fn formats() {
        assert_eq!(money("de", 1234), "12,34 €");
        assert_eq!(money("en", 1205), "€12.05");
        assert_eq!((money("de", -150), money("de", -5), money("en", -4900)), ("-1,50 €".into(), "-0,05 €".into(), "-€49.00".into()));
        assert_eq!(date("de", "2027-01-30"), "30.01.2027");
        assert_eq!(date("de", "2027-01-30 14:05:09"), "30.01.2027 14:05");
        assert_eq!(date("en", "2027-01-30 14:05:09"), "2027-01-30 14:05");
        for other in ["–", "", "2027-1-3", "ab-cd-efgh"] {
            assert_eq!(date("de", other), other);
        }
    }

    /// Every text used in templates and code has a German translation, and the German file
    /// carries nothing that is no longer used.
    #[test]
    fn german_is_complete() {
        fn files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() { files(&path, out) } else { out.push(path) }
            }
        }
        let mut sources = vec![];
        files("templates".as_ref(), &mut sources);
        files("src".as_ref(), &mut sources);

        let mut used = std::collections::BTreeSet::new();
        for path in sources.iter().filter(|p| !p.ends_with("i18n.rs")) {
            let text = std::fs::read_to_string(path).unwrap();
            for marker in ["_(\"", "tr(\"", "trf(\"", "key(\"", "logf(\""] {
                for (at, _) in text.match_indices(marker) {
                    let rest = &text[at + marker.len()..];
                    used.insert(rest[..rest.find('"').unwrap()].to_owned());
                }
            }
            // `tf(&lang, "text", ...)`: the key is the first string literal of the call.
            for (at, _) in text.match_indices("tf(") {
                let rest = &text[at + 3..];
                if let Some(start) = rest.find('"').filter(|s| !rest[..*s].contains(')')) {
                    let rest = &rest[start + 1..];
                    used.insert(rest[..rest.find('"').unwrap()].to_owned());
                }
            }
        }
        // Looked up by value at runtime: statuses and billing cycles (the `label` filter).
        for dynamic in ["pending", "active", "suspended", "cancelled", "unpaid", "past due", "paid", "open", "answered", "closed", "once", "monthly", "quarterly", "half-yearly", "yearly"] {
            used.insert(dynamic.to_owned());
        }
        // Keys of the data our own agent returns; shown translated on the service page.
        let csv_head = ["Number", "Date", "Net", "VAT rate %", "VAT", "Gross", "Paid on", "Cancels", "Country"];
        for dynamic in ["Disk usage", "Measure disk usage", "User", "Password", "Web directory", "Database", "Database user", "Database password", "Database host", "Additional domains", "Add a domain", "Remove a domain", "New database password", "Create backup", "Restore backup", "Backup file", "Backups", "Disk space", "Set scheduled task", "Remove scheduled task", "Scheduled task",
    "Add a mailbox", "New mailbox password", "Remove a mailbox with its mail, or a forwarding address", "Add a forwarding address", "Address (*@example.org for all others) and where its mail goes, e.g. info@example.org kim@example.com", "Address, e.g. info@example.org", "Address", "Mail server (user name: the address)",
    "Schedule and command, e.g. */15 * * * * php public/cron.php", "Domain", "More databases", "Add a database", "Remove a database with its content", "Name of a few letters and digits, e.g. shop", "_language", "SSH key", "Set SSH key for SFTP", "Remove SSH key", "Public key, e.g. ssh-ed25519 AAAA... name (replaces the one before)"].into_iter().chain(csv_head) {
            used.insert(dynamic.to_owned());
        }

        let de = &catalogs()["de"];
        let missing: Vec<_> = used.iter().filter(|k| !de.contains_key(*k)).collect();
        assert!(missing.is_empty(), "missing in locales/de.json: {missing:#?}");
        let unused: Vec<_> = de.keys().filter(|k| !used.contains(*k)).collect();
        assert!(unused.is_empty(), "unused in locales/de.json: {unused:#?}");

        // The informal variant only overrides German texts, and none of its texts is formal.
        let du = &catalogs()["de-du"];
        let stray: Vec<_> = du.keys().filter(|k| !de.contains_key(*k)).collect();
        assert!(stray.is_empty(), "in locales/de-du.json but not in de.json: {stray:#?}");
        let formal = |text: &str| text.split(|c: char| !c.is_alphanumeric()).any(|w| ["Sie", "Ihr", "Ihre", "Ihrer", "Ihrem", "Ihren", "Ihnen"].contains(&w));
        let need_du: Vec<_> = de.iter().filter(|(k, v)| formal(v) && !du.contains_key(*k)).map(|(k, _)| k).collect();
        assert!(need_du.is_empty(), "formal in de.json without an informal text in de-du.json: {need_du:#?}");
        assert!(!du.values().any(|v| formal(v)));
    }
}
