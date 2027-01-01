//! What the actions mean for a web hosting account.
//!
//! Account `wn<service id>` owns `<web_root>/wn<id>` (mode 750; nginx reads it through the
//! account's group), an nginx vhost for the ordered domain and, where configured, its own
//! PHP-FPM pool running as that user, a database of the same name and a Let's Encrypt certificate.

use crate::mail;
use crate::system::System;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use webnoobs_module::{Action, ServiceCtx};

pub struct Config {
    pub web_root: String,
    pub nginx_dir: String,
    pub nginx_user: String,
    /// Shell command, e.g. `systemctl reload nginx`.
    pub nginx_reload: String,
    /// Empty = no PHP.
    pub php_pool_dir: String,
    pub php_socket_dir: String,
    pub php_reload: String,
    /// Host name clients connect to with SFTP.
    pub public_host: String,
    /// Shell command that runs SQL from stdin as database admin, e.g. `mysql`. Empty = no databases.
    pub mysql: String,
    /// Where cron reads job files (`/etc/cron.d`). Empty = clients get no scheduled tasks.
    pub cron_dir: String,
    /// Mount point of the filesystem with user quotas that holds `web_root`. Empty = no disk limits.
    pub quota_filesystem: String,
    /// Shell command that writes a database's dump to stdout as database admin; the database name is appended.
    pub mysqldump: String,
    /// Contact address for Let's Encrypt. Empty = no HTTPS.
    pub certbot_email: String,
    /// HTTP/2 on the HTTPS sites: `on` writes `http2 on;` (nginx from 1.25.1), `listen` the older
    /// `listen 443 ssl http2;` (any nginx; newer ones warn that it is deprecated). Empty = HTTP/1.1.
    pub http2: String,
    /// Where certbot keeps certificates: `<cert_dir>/<domain>/fullchain.pem`.
    pub cert_dir: String,
    /// Where the mailbox tables for Postfix and Dovecot are kept (see mail.rs). Empty = no mailboxes.
    pub mail_dir: String,
    /// Shell command run after the tables changed, e.g. `postmap /etc/webnoobs-mail/mailboxes && …`.
    pub mail_update: String,
}

struct Account<'a> {
    cfg: &'a Config,
    user: String,
    home: String,
    vhost: String,
    pool: String,
    socket: String,
}

impl<'a> Account<'a> {
    fn new(cfg: &'a Config, service_id: i64) -> Result<Self> {
        if service_id <= 0 {
            bail!("invalid service id {service_id}");
        }
        // The name comes from the id alone, so nothing the client typed ends up in a user name or path.
        let user = format!("wn{service_id}");
        Ok(Self {
            cfg,
            home: format!("{}/{user}", cfg.web_root),
            vhost: format!("{}/webnoobs-{user}.conf", cfg.nginx_dir),
            pool: format!("{}/webnoobs-{user}.conf", cfg.php_pool_dir),
            socket: format!("{}/webnoobs-{user}.sock", cfg.php_socket_dir),
            user,
        })
    }

    fn php(&self) -> bool {
        !self.cfg.php_pool_dir.is_empty()
    }

    fn fullchain(&self, domain: &str) -> String {
        format!("{}/{domain}/fullchain.pem", self.cfg.cert_dir)
    }

    /// The vhost for the account's state, with HTTPS once a certificate exists.
    fn site(&self, sys: &mut impl System, domain: &str, suspended: bool) -> String {
        let aliases = self.aliases(sys, domain);
        self.site_with(sys, domain, &aliases, suspended)
    }

    fn site_with(&self, sys: &mut impl System, domain: &str, aliases: &[String], suspended: bool) -> String {
        let tls = !self.cfg.certbot_email.is_empty() && sys.read(&self.fullchain(domain)).is_some();
        self.vhost_conf(domain, aliases, suspended, tls)
    }

    /// The account's additional domains. The agent keeps no state of its own: they live in the vhost.
    fn aliases(&self, sys: &mut impl System, domain: &str) -> Vec<String> {
        let www = format!("www.{domain}");
        let conf = sys.read(&self.vhost).unwrap_or_default();
        served_names(&conf).into_iter().filter(|n| *n != domain && *n != www).map(str::to_owned).collect()
    }

    /// Asks Let's Encrypt for a certificate unless there is one. Returns whether there is one now.
    /// Failing is normal while the domain does not point at this server yet; `retry_certificates`
    /// tries again later.
    /// `reissue` asks again although there is one, because the set of domains changed.
    fn certificate(&self, sys: &mut impl System, domain: &str, aliases: &[String], reissue: bool) -> Result<bool> {
        if self.cfg.certbot_email.is_empty() {
            return Ok(false);
        }
        if !reissue && sys.read(&self.fullchain(domain)).is_some() {
            return Ok(true);
        }
        let (public, www) = (format!("{}/public", self.home), format!("www.{domain}"));
        let mut base = vec![
            "certonly", "--non-interactive", "--agree-tos", "--email", &self.cfg.certbot_email,
            "--webroot", "-w", &public, "--cert-name", domain, "--renew-with-new-domains", "-d", domain,
        ];
        base.extend(aliases.iter().flat_map(|alias| ["-d", alias.as_str()]));
        // With www if it resolves, else without.
        Ok(sys.check("certbot", &[&base[..], &["-d", &www]].concat())? || sys.check("certbot", &base)?)
    }

    fn sql(&self, sys: &mut impl System, statements: &str) -> Result<()> {
        if self.cfg.mysql.is_empty() {
            return Ok(());
        }
        sys.run("sh", &["-c", &self.cfg.mysql], statements).context("database")
    }

    /// Writes the vhost for the account's state; suspended accounts get no PHP pool.
    fn publish_site(&self, sys: &mut impl System, domain: &str, suspended: bool) -> Result<()> {
        let conf = self.site(sys, domain, suspended);
        self.publish(sys, Some(conf), !suspended)
    }

    fn vhost_conf(&self, domain: &str, aliases: &[String], suspended: bool, tls: bool) -> String {
        let body = if suspended {
            "    default_type text/plain;\n    return 503 \"This site is suspended.\\n\";\n".to_owned()
        } else {
            let php = if self.php() {
                format!(
                    "    location ~ \\.php$ {{\n        try_files $uri =404;\n        include fastcgi_params;\n        \
                     fastcgi_param SCRIPT_FILENAME $document_root$fastcgi_script_name;\n        \
                     fastcgi_param PHP_VALUE \"upload_max_filesize={mb}M\npost_max_size={mb}M\";\n        \
                     fastcgi_pass unix:{};\n    }}\n",
                    self.socket,
                    mb = UPLOAD_MB
                )
            } else {
                // Without PHP, never hand out script sources as downloads.
                "    location ~ \\.php$ { return 404; }\n".to_owned()
            };
            // An address that is no file goes to the site's index.php, as WordPress, Laravel and
            // the like expect for their own addresses; without one it is a 404 as before.
            let fallback = if self.php() { "/index.php?$args" } else { "=404" };
            format!(
                "    root {}/public;\n    index index.php index.html;\n    client_max_body_size {UPLOAD_MB}m;\n    \
                 # Hidden files (.env, .git, .htpasswd) hold passwords and sources; only .well-known is public.\n    \
                 location ~ /\\.(?!well-known/) {{ return 404; }}\n    \
                 location / {{ try_files $uri $uri/ {fallback}; }}\n{php}",
                self.home
            )
        };
        let head = "# Managed by webnoobs-agent. Changes are overwritten.\n";
        let names = format!("    server_name {domain} www.{domain}{};\n", aliases.iter().map(|a| format!(" {a}")).collect::<String>());
        if !tls {
            return format!("{head}server {{\n    listen 80;\n    listen [::]:80;\n{names}{body}}}\n");
        }
        // Port 80 keeps answering Let's Encrypt's renewal checks and sends everyone else to HTTPS.
        // The syntax for HTTP/2 differs between nginx versions, so the operator says which one (HTTP2).
        let (on_listen, own_line) = match self.cfg.http2.as_str() {
            "on" => ("", "    http2 on;\n"),
            "listen" => (" http2", ""),
            _ => ("", ""),
        };
        format!(
            "{head}server {{\n    listen 80;\n    listen [::]:80;\n{names}    \
             location /.well-known/acme-challenge/ {{ root {home}/public; }}\n    \
             location / {{ return 301 https://$host$request_uri; }}\n}}\n\
             server {{\n    listen 443 ssl{on_listen};\n    listen [::]:443 ssl{on_listen};\n{own_line}{names}    \
             ssl_certificate {dir}/{domain}/fullchain.pem;\n    ssl_certificate_key {dir}/{domain}/privkey.pem;\n{body}}}\n",
            home = self.home,
            dir = self.cfg.cert_dir,
        )
    }

    fn pool_conf(&self) -> String {
        let (user, nginx) = (&self.user, &self.cfg.nginx_user);
        format!(
            "; Managed by webnoobs-agent. Changes are overwritten.\n[webnoobs-{user}]\nuser = {user}\ngroup = {user}\n\
             listen = {}\nlisten.owner = {nginx}\nlisten.group = {nginx}\npm = ondemand\npm.max_children = 5\n\
             pm.process_idle_timeout = 30s\nphp_admin_value[open_basedir] = {}:/tmp\n",
            self.socket, self.home
        )
    }

    /// Writes vhost and pool, has nginx check the result and reloads. A vhost nginx rejects is
    /// removed again so one bad account can't stop nginx from reloading for everyone.
    fn publish(&self, sys: &mut impl System, vhost: Option<String>, pool: bool) -> Result<()> {
        if self.php() {
            if pool {
                sys.write(&self.pool, &self.pool_conf())?;
            } else {
                sys.remove(&self.pool)?;
            }
        }
        match vhost {
            Some(conf) => sys.write(&self.vhost, &conf)?,
            None => sys.remove(&self.vhost)?,
        }
        if let Err(e) = sys.run("nginx", &["-t"], "") {
            sys.remove(&self.vhost)?;
            return Err(e.context("nginx rejected the configuration; the vhost was removed again"));
        }
        for reload in [&self.cfg.php_reload, &self.cfg.nginx_reload] {
            if !reload.is_empty() {
                sys.run("sh", &["-c", reload], "")?;
            }
        }
        Ok(())
    }
}

/// The largest upload a site takes, in megabytes. nginx alone stops at 1, PHP at 2: too little
/// for a photo or a plugin.
// shortcut: one size for every account, make it a product setting when a plan needs more.
const UPLOAD_MB: u32 = 64;

/// Lowercases and checks a host name. Strict on purpose: the result is written into nginx config.
pub fn valid_domain(input: &str) -> Result<String> {
    let domain = input.trim().trim_end_matches('.').to_ascii_lowercase();
    let label_ok = |l: &str| {
        (1..=63).contains(&l.len())
            && l.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !l.starts_with('-')
            && !l.ends_with('-')
    };
    if domain.len() > 253 || domain.split('.').count() < 2 || !domain.split('.').all(label_ok) {
        return Err(say("\"{}\" is not a valid domain (expected e.g. example.org)", &[input.trim()]));
    }
    Ok(domain)
}

fn password() -> Result<String> {
    const ALPHABET: &[u8] = b"abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut out = String::new();
    while out.len() < 20 {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
        // Rejecting bytes past the last full multiple keeps every character equally likely.
        let limit = 256 - 256 % ALPHABET.len();
        out.extend(bytes.iter().filter(|b| (**b as usize) < limit).map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char));
    }
    out.truncate(20);
    Ok(out)
}

/// Every host name a vhost written by `vhost_conf` serves; the account's own domain comes first.
fn served_names(conf: &str) -> Vec<&str> {
    let line = conf.split_once("server_name ").and_then(|(_, rest)| rest.split_once(';')).map_or("", |(names, _)| names);
    line.split(' ').filter(|n| !n.is_empty()).collect()
}

fn served_domain(conf: &str) -> Option<&str> {
    served_names(conf).first().copied()
}

/// Limits the account's files to the product's `"disk_mb"` (module configuration), or lifts the
/// limit if the product names none. Returns the limit as shown to the client. The database is
/// not counted: its files belong to the database server.
fn set_quota(sys: &mut impl System, cfg: &Config, user: &str, svc: &ServiceCtx) -> Result<Option<String>> {
    if cfg.quota_filesystem.is_empty() {
        return Ok(None);
    }
    let mb = svc.config["disk_mb"].as_u64().unwrap_or(0);
    let kb = (mb * 1024).to_string();
    // Block soft and hard limit alike, no limit on the number of files.
    sys.run("setquota", &["-u", user, &kb, &kb, "0", "0", &cfg.quota_filesystem], "").context("setting the disk quota")?;
    Ok((mb > 0).then(|| format!("{mb} MB")))
}

/// Run as the account's user in its home directory ($1): packs everything but the backups
/// themselves and keeps the three newest. tar's exit status 1 only means a file changed meanwhile.
const BACKUP: &str = r#"set -e; umask 077; cd "$1"; mkdir -p backups
name="site-$(date +%Y%m%d-%H%M%S).tar.gz"
tar -czf "backups/.$name.part" --exclude=./backups . || [ $? -eq 1 ]
mv "backups/.$name.part" "backups/$name"; rm -f database.sql
ls -1 backups | grep -E '^site-[0-9]{8}-[0-9]{6}\.tar\.gz$' | sort -r | tail -n +4 | while read -r old; do rm -f "backups/$old"; done"#;

/// `site-20260131-235959.tar.gz` and nothing else: the name goes into a shell command.
fn backup_name(name: &str) -> bool {
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    name.strip_prefix("site-").and_then(|rest| rest.strip_suffix(".tar.gz")).and_then(|stamp| stamp.split_once('-')).is_some_and(|(day, time)| digits(day, 8) && digits(time, 6))
}

/// The account's backups, newest first.
fn backups(sys: &mut impl System, acct: &Account) -> Vec<String> {
    let mut names: Vec<String> = sys.list(&format!("{}/backups", acct.home)).into_iter().filter(|name| backup_name(name)).collect();
    names.sort_by(|a, b| b.cmp(a));
    names
}

/// What the client can do with the account themselves, offered on the service page.
fn offered_actions(cfg: &Config) -> Value {
    let mut actions = vec![
        json!({ "name": "add-domain", "label": "Add a domain", "ask": "Domain" }),
        json!({ "name": "remove-domain", "label": "Remove a domain", "ask": "Domain" }),
        json!({ "name": "backup", "label": "Create backup" }),
        json!({ "name": "restore-backup", "label": "Restore backup", "ask": "Backup file" }),
        json!({ "name": "usage", "label": "Measure disk usage" }),
    ];
    if !cfg.mysql.is_empty() {
        actions.push(json!({ "name": "new-database-password", "label": "New database password" }));
    }
    if !cfg.cron_dir.is_empty() {
        actions.push(json!({ "name": "set-cron", "label": "Set scheduled task", "ask": "Schedule and command, e.g. */15 * * * * php public/cron.php" }));
        actions.push(json!({ "name": "remove-cron", "label": "Remove scheduled task" }));
    }
    if !cfg.mail_dir.is_empty() {
        actions.push(json!({ "name": "add-mailbox", "label": "Add a mailbox", "ask": "Address, e.g. info@example.org" }));
        actions.push(json!({ "name": "new-mailbox-password", "label": "New mailbox password", "ask": "Address" }));
        actions.push(json!({ "name": "add-forward", "label": "Add a forwarding address", "ask": "Address (*@example.org for all others) and where its mail goes, e.g. info@example.org kim@example.com" }));
        actions.push(json!({ "name": "remove-mailbox", "label": "Remove a mailbox with its mail, or a forwarding address", "ask": "Address" }));
    }
    json!(actions)
}

impl Account<'_> {
    /// Sets the account's one scheduled task (`*/15 * * * * php public/cron.php`: five cron time
    /// fields, then a command), or removes it. The command runs as the account's user in its home
    /// directory, so it can do what the account's PHP can do anyway. Returns the task as stored.
    // shortcut: one task per account, more when clients ask for them.
    fn schedule(&self, sys: &mut impl System, task: Option<&str>) -> Result<Option<String>> {
        if self.cfg.cron_dir.is_empty() {
            return Ok(None);
        }
        // cron ignores files with a dot in their name; this one has none.
        let file = format!("{}/webnoobs-{}", self.cfg.cron_dir, self.user);
        let Some(task) = task else {
            sys.remove(&file)?;
            return Ok(None);
        };
        let mut words = task.split_whitespace();
        let times: Vec<&str> = words.by_ref().take(5).collect();
        let command = words.collect::<Vec<_>>().join(" ");
        // The line goes into a file cron reads as root: nothing may break out of its one line.
        // cron turns % into a line break, so that is refused too.
        if times.len() != 5
            || command.is_empty()
            || times.iter().any(|t| !t.bytes().all(|b| b.is_ascii_digit() || b"*/,-".contains(&b)))
            || task.chars().any(|c| c.is_control() || c == '%')
        {
            return Err(say("A scheduled task is five time fields and a command, like: */15 * * * * php public/cron.php (digits, * / , - in the time fields; no % in the command)", &[]));
        }
        let task = format!("{} {command}", times.join(" "));
        sys.write(
            &file,
            &format!(
                "# Written by webnoobs-agent. Changes here are overwritten.\nSHELL=/bin/sh\nMAILTO=\"\"\n{} {} cd {} && {command}\n",
                times.join(" "),
                self.user,
                self.home
            ),
        )?;
        Ok(Some(task))
    }
}

fn conf_has_tls(sys: &mut impl System, acct: &Account) -> bool {
    sys.read(&acct.vhost).is_some_and(|conf| conf.contains("listen 443"))
}

/// Tries again for every running site that has no certificate yet (its domain may point here by now).
pub fn retry_certificates(sys: &mut impl System, cfg: &Config) -> Result<()> {
    for name in sys.list(&cfg.nginx_dir) {
        let id = name.strip_prefix("webnoobs-wn").and_then(|n| n.strip_suffix(".conf")).and_then(|n| n.parse().ok());
        let (Some(id), Some(conf)) = (id, sys.read(&format!("{}/{name}", cfg.nginx_dir))) else { continue };
        if conf.contains("listen 443") || conf.contains("return 503") {
            continue;
        }
        let (acct, Some(domain)) = (Account::new(cfg, id)?, served_domain(&conf)) else { continue };
        let aliases = acct.aliases(sys, domain);
        if acct.certificate(sys, domain, &aliases, false)? {
            acct.publish_site(sys, domain, false)?;
        }
    }
    Ok(())
}

/// Rewrites every site whose configuration is not what this version writes (after an update of
/// the agent), suspended ones as suspended. Run at start.
pub fn refresh_sites(sys: &mut impl System, cfg: &Config) -> Result<()> {
    // `publish` removes a vhost nginx rejects; with nginx broken beforehand that would be every site.
    sys.run("nginx", &["-t"], "").context("nginx rejects its configuration as it is; no site was rewritten")?;
    for name in sys.list(&cfg.nginx_dir) {
        let id = name.strip_prefix("webnoobs-wn").and_then(|n| n.strip_suffix(".conf")).and_then(|n| n.parse().ok());
        let (Some(id), Some(conf)) = (id, sys.read(&format!("{}/{name}", cfg.nginx_dir))) else { continue };
        let (acct, Some(domain)) = (Account::new(cfg, id)?, served_domain(&conf)) else { continue };
        let suspended = conf.contains("return 503");
        if acct.site(sys, domain, suspended) == conf {
            continue;
        }
        if let Err(e) = acct.publish_site(sys, domain, suspended) {
            // The site keeps running on what it had.
            sys.write(&acct.vhost, &conf)?;
            eprintln!("site {domain} keeps its old configuration: {e:#}");
        }
    }
    Ok(())
}

/// Another account's vhost that already serves this domain, if any.
fn domain_owner(sys: &mut impl System, acct: &Account, domain: &str) -> Option<String> {
    // Taken means: someone serves the name itself or its www twin.
    let (www, bare) = (format!("www.{domain}"), domain.strip_prefix("www.").unwrap_or(domain));
    let own = acct.vhost.rsplit('/').next().unwrap_or_default().to_owned();
    sys.list(&acct.cfg.nginx_dir).into_iter().filter(|name| name.starts_with("webnoobs-") && *name != own).find(|name| {
        let conf = sys.read(&format!("{}/{name}", acct.cfg.nginx_dir)).unwrap_or_default();
        served_names(&conf).iter().any(|n| *n == domain || *n == www || *n == bare)
    })
}

thread_local! {
    /// Language of whoever reads this request's error message; `apply` sets it.
    static LANGUAGE: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// The messages a client may get to read, in German; worded without "Sie" or "du" so they fit
/// formal and informal German alike. Everything else stays English, for the admin.
const GERMAN: &[(&str, &str)] = &[
    ("\"{}\" is not a valid domain (expected e.g. example.org)", "„{}“ ist keine gültige Domain (erwartet wird z. B. example.org)"),
    ("The domain {} is already in use on this server ({})", "Die Domain {} wird auf diesem Server bereits verwendet ({})"),
    ("{} already belongs to this account", "{} gehört bereits zu diesem Konto"),
    ("{} is not an additional domain of this account", "{} ist keine zusätzliche Domain dieses Kontos"),
    (
        "Let's Encrypt could not verify {}. Point the domain at this server first, then add it again.",
        "Let's Encrypt konnte {} nicht prüfen. Die Domain muss zuerst auf diesen Server zeigen; danach bitte erneut hinzufügen.",
    ),
    (
        "There is no backup named \"{}\". The names are listed on the service page.",
        "Eine Sicherung namens „{}“ gibt es nicht. Die Namen stehen auf der Seite des Dienstes.",
    ),
    (
        "A scheduled task is five time fields and a command, like: */15 * * * * php public/cron.php (digits, * / , - in the time fields; no % in the command)",
        "Eine geplante Aufgabe besteht aus fünf Zeitfeldern und einem Befehl, zum Beispiel: */15 * * * * php public/cron.php (in den Zeitfeldern Ziffern, * / , -; kein % im Befehl)",
    ),
    ("\"{}\" is not a mailbox address of this account (expected e.g. info@{})", "„{}“ ist keine Postfach-Adresse dieses Kontos (erwartet wird z. B. info@{})"),
    ("The address {} already exists", "Die Adresse {} gibt es bereits"),
    ("An account holds at most {} addresses", "Ein Konto fasst höchstens {} Adressen"),
    ("There is no mailbox {}", "Ein Postfach {} gibt es nicht"),
    ("There is no address {}", "Eine Adresse {} gibt es nicht"),
    (
        "\"{}\" is no address mail can be forwarded to (expected e.g. kim@example.com, and not the address itself)",
        "„{}“ ist keine Adresse, an die weitergeleitet werden kann (erwartet wird z. B. kim@example.com, und nicht die Adresse selbst)",
    ),
    ("{} still has mail addresses. Remove them first.", "{} hat noch Mail-Adressen. Diese müssen zuerst entfernt werden."),
];

/// An error for the reader of this request: in German if they read German and we have the
/// text, else in English. `{}` stands for the next of `args`.
pub fn say(text: &str, args: &[&str]) -> anyhow::Error {
    let german = LANGUAGE.with(|l| l.borrow().starts_with("de"));
    let text = GERMAN.iter().find(|(english, _)| german && *english == text).map_or(text, |(_, de)| de);
    let mut parts = text.split("{}");
    let mut message = parts.next().unwrap_or_default().to_owned();
    for (part, arg) in parts.zip(args) {
        message += arg;
        message += part;
    }
    anyhow!(message)
}

pub fn apply(sys: &mut impl System, cfg: &Config, action: Action, svc: &ServiceCtx) -> Result<Option<Value>> {
    LANGUAGE.with(|l| l.replace(svc.language.clone()));
    let acct = Account::new(cfg, svc.service_id)?;
    let user = acct.user.as_str();
    match action {
        Action::Create => {
            let domain = valid_domain(&svc.label)?;
            if let Some(other) = domain_owner(sys, &acct, &domain) {
                return Err(say("The domain {} is already in use on this server ({})", &[&domain, &other]));
            }
            sys.run("groupadd", &["--force", "webnoobs"], "")?;
            if !sys.check("id", &["-u", user])? {
                // No shell: access is SFTP only (see README for the sshd Match block).
                sys.run(
                    "useradd",
                    &["--create-home", "--home-dir", &acct.home, "--shell", "/usr/sbin/nologin", "--groups", "webnoobs", user],
                    "",
                )?;
            }
            let disk = set_quota(sys, cfg, user, svc)?;
            // Always a fresh password, so a retried create still ends with one the client was told.
            let password = password()?;
            sys.run("chpasswd", &[], &format!("{user}:{password}\n")).context("setting the password")?;
            let public = format!("{}/public", acct.home);
            sys.run("mkdir", &["-p", &public], "")?;
            let index = format!("{public}/index.html");
            if sys.read(&index).is_none() && sys.read(&format!("{public}/index.php")).is_none() {
                sys.write(&index, &format!("<!doctype html><meta charset=\"utf-8\"><title>{domain}</title><h1>{domain}</h1><p>A new website is coming soon.</p>\n"))?;
            }
            sys.run("chown", &["-R", &format!("{user}:{user}"), &acct.home], "")?;
            sys.run("chmod", &["750", &acct.home], "")?;
            // nginx may read this account's files through its group; other accounts may not.
            sys.run("usermod", &["--append", "--groups", user, &cfg.nginx_user], "")?;
            acct.publish_site(sys, &domain, false)?;
            // The site has to answer on port 80 before Let's Encrypt can check the domain.
            let aliases = acct.aliases(sys, &domain);
            if !acct.site(sys, &domain, false).contains("listen 443") && acct.certificate(sys, &domain, &aliases, false)? {
                acct.publish_site(sys, &domain, false)?;
            }
            let mut data = json!({
                "Domain": domain,
                "User": user,
                "Password": password,
                "SFTP": format!("sftp://{user}@{}", cfg.public_host),
                "Web directory": "public/",
                "_actions": offered_actions(cfg),
            });
            if !aliases.is_empty() {
                data["Additional domains"] = json!(aliases.join(", "));
            }
            if let Some(disk) = disk {
                data["Disk space"] = json!(disk);
            }
            if !cfg.mysql.is_empty() {
                // The alphabet of `password` has no quotes or backslashes, so it is safe inside the SQL string.
                let db_password = self::password()?;
                acct.sql(sys, &format!(
                    "CREATE DATABASE IF NOT EXISTS `{user}`;\n\
                     CREATE USER IF NOT EXISTS '{user}'@'localhost' IDENTIFIED BY '{db_password}';\n\
                     ALTER USER '{user}'@'localhost' IDENTIFIED BY '{db_password}' ACCOUNT UNLOCK;\n\
                     GRANT ALL PRIVILEGES ON `{user}`.* TO '{user}'@'localhost';\n"
                ))?;
                data["Database"] = json!(user);
                data["Database user"] = json!(user);
                data["Database password"] = json!(db_password);
                data["Database host"] = json!("localhost");
            }
            Ok(Some(data))
        }
        Action::Suspend => {
            let domain = valid_domain(&svc.label)?;
            sys.run("usermod", &["--lock", "--expiredate", "1", user], "")?;
            acct.schedule(sys, None)?;
            acct.publish_site(sys, &domain, true)?;
            acct.sql(sys, &format!("ALTER USER IF EXISTS '{user}'@'localhost' ACCOUNT LOCK;\n"))?;
            mail::suspend(sys, cfg, user, true)?;
            Ok(None)
        }
        Action::Unsuspend => {
            let domain = valid_domain(&svc.label)?;
            sys.run("usermod", &["--unlock", "--expiredate", "", user], "")?;
            // The task the client had set is in the service's data.
            if let Some(task) = svc.data["Scheduled task"].as_str() {
                acct.schedule(sys, Some(task))?;
            }
            acct.publish_site(sys, &domain, false)?;
            acct.sql(sys, &format!("ALTER USER IF EXISTS '{user}'@'localhost' ACCOUNT UNLOCK;\n"))?;
            mail::suspend(sys, cfg, user, false)?;
            Ok(None)
        }
        Action::Password => {
            let password = password()?;
            sys.run("chpasswd", &[], &format!("{user}:{password}\n")).context("setting the password")?;
            // The database password stays: the site's own configuration holds a copy of it.
            let mut data = if svc.data.is_object() { svc.data.clone() } else { json!({}) };
            data["Password"] = json!(password);
            Ok(Some(data))
        }
        // The new plan's disk limit is the one thing that differs between plans here.
        Action::Change => {
            let disk = set_quota(sys, cfg, user, svc)?;
            let mut data = if svc.data.is_object() { svc.data.clone() } else { json!({}) };
            match disk {
                Some(disk) => data["Disk space"] = json!(disk),
                None => drop(data.as_object_mut().and_then(|d| d.remove("Disk space"))),
            }
            Ok(Some(data))
        }
        Action::Renew => Ok(None),
        Action::Custom if svc.custom_action == "backup" => {
            if !cfg.mysql.is_empty() {
                // Root makes the dump, the account's own user writes it into the home directory:
                // whatever the client has put at that path, only their own rights apply.
                let script = format!(
                    "set -e; tmp=$(mktemp); trap 'rm -f \"$tmp\"' EXIT; {} \"$1\" > \"$tmp\"; \
                     runuser -u \"$1\" -- sh -c 'umask 077; cat > \"$1/database.sql\"' sh \"$2\" < \"$tmp\"",
                    cfg.mysqldump
                );
                sys.run("sh", &["-c", &script, "sh", user, &acct.home], "").context("dumping the database")?;
            }
            // shortcut: runs while the request waits, so a site of many gigabytes outlasts the core's
            // two-minute timeout (the backup still finishes); make it a background job when sites grow.
            sys.run("runuser", &["-u", user, "--", "sh", "-c", BACKUP, "sh", &acct.home], "").context("writing the backup")?;
            let mut data = if svc.data.is_object() { svc.data.clone() } else { json!({}) };
            data["_actions"] = offered_actions(cfg);
            data["Backups"] = json!(backups(sys, &acct).join(", "));
            Ok(Some(data))
        }
        Action::Custom if svc.custom_action == "restore-backup" => {
            let name = svc.custom_input.trim();
            if !backup_name(name) || !backups(sys, &acct).iter().any(|b| b == name) {
                return Err(say("There is no backup named \"{}\". The names are listed on the service page.", &[name]));
            }
            // Unpacked by the account's own user, over what is there: files made since stay.
            let unpack = "set -e; cd \"$1\"; rm -f database.sql; tar -xzf \"backups/$2\"";
            sys.run("runuser", &["-u", user, "--", "sh", "-c", unpack, "sh", &acct.home, name], "").context("unpacking the backup")?;
            // The dump comes from the client's own files, so it must not run with more rights than
            // the client's database user has. The password travels on stdin, not in the process list.
            if let (Some(client), Some(db_password)) = (cfg.mysql.split_whitespace().next(), svc.data["Database password"].as_str()) {
                let import = format!(
                    "read -r MYSQL_PWD; export MYSQL_PWD; cd \"$1\"; [ -f database.sql ] || exit 0; {client} -u \"$2\" \"$2\" < database.sql; rm -f database.sql"
                );
                sys.run("runuser", &["-u", user, "--", "sh", "-c", &import, "sh", &acct.home, user], &format!("{db_password}\n")).context("restoring the database")?;
            }
            Ok(None)
        }
        Action::Custom if svc.custom_action == "usage" => {
            // The result goes through a file under /run, where only root writes.
            let out = format!("/run/webnoobs-usage-{user}");
            sys.run("sh", &["-c", "du -sm \"$1\" | cut -f1 > \"$2\"", "sh", &acct.home, &out], "").context("measuring the account")?;
            let megabytes: u64 = sys.read(&out).unwrap_or_default().trim().parse().context("reading the measured size")?;
            sys.remove(&out)?;
            let mut data = if svc.data.is_object() { svc.data.clone() } else { json!({}) };
            data["_actions"] = offered_actions(cfg);
            data["Disk usage"] = json!(format!("{megabytes} MB"));
            Ok(Some(data))
        }
        Action::Custom if matches!(svc.custom_action.as_str(), "set-cron" | "remove-cron") => {
            let task = if svc.custom_action == "set-cron" { acct.schedule(sys, Some(&svc.custom_input))? } else { acct.schedule(sys, None)? };
            let mut data = if svc.data.is_object() { svc.data.clone() } else { json!({}) };
            data["_actions"] = offered_actions(cfg);
            match task {
                Some(task) => data["Scheduled task"] = json!(task),
                None => drop(data.as_object_mut().and_then(|d| d.remove("Scheduled task"))),
            }
            Ok(Some(data))
        }
        Action::Custom if svc.custom_action == "new-database-password" => {
            if cfg.mysql.is_empty() {
                bail!("this server has no databases");
            }
            // The site's own configuration holds a copy, which the client has to update: hence a
            // separate action instead of doing it together with the SFTP password.
            let db_password = self::password()?;
            acct.sql(sys, &format!("ALTER USER '{user}'@'localhost' IDENTIFIED BY '{db_password}';\n"))?;
            let mut data = if svc.data.is_object() { svc.data.clone() } else { json!({}) };
            data["Database password"] = json!(db_password);
            Ok(Some(data))
        }
        Action::Custom if matches!(svc.custom_action.as_str(), "add-mailbox" | "new-mailbox-password" | "remove-mailbox" | "add-forward") => {
            if cfg.mail_dir.is_empty() {
                bail!("this server has no mailboxes");
            }
            // A mailbox lives at one of the account's own domains.
            let domain = valid_domain(&svc.label)?;
            let mut domains = acct.aliases(sys, &domain);
            domains.insert(0, domain);
            // A forwarding address comes with its target: "info@example.org kim@example.com".
            let (input, target) = svc.custom_input.trim().split_once(char::is_whitespace).unwrap_or((&svc.custom_input, ""));
            // "*@example.org" forwards whatever no other address of the domain takes.
            let catch_all = input.strip_prefix("*@").map(str::to_ascii_lowercase).filter(|d| svc.custom_action != "add-mailbox" && domains.contains(d));
            let address = match catch_all {
                Some(domain) => format!("*@{domain}"),
                None => mail::valid_address(input, &domains)?,
            };
            let mut data = if svc.data.is_object() { svc.data.clone() } else { json!({}) };
            data["_actions"] = offered_actions(cfg);
            if svc.custom_action == "remove-mailbox" {
                mail::remove(sys, cfg, user, &address)?;
                data.as_object_mut().map(|d| d.remove(&address));
            } else if svc.custom_action == "add-forward" {
                let Some(target) = mail::valid_target(target).filter(|target| *target != address) else {
                    return Err(say("\"{}\" is no address mail can be forwarded to (expected e.g. kim@example.com, and not the address itself)", &[target.trim()]));
                };
                mail::forward(sys, cfg, user, &address, &target)?;
                data[&address] = json!(format!("→ {target}"));
            } else {
                // The service page lists each mailbox with its password, like the other logins.
                let password = password()?;
                mail::set(sys, cfg, user, &address, &password, svc.custom_action == "add-mailbox")?;
                data[&address] = json!(password);
                data["Mail server (user name: the address)"] = json!(format!("{}, IMAP 993, SMTP 587", cfg.public_host));
            }
            Ok(Some(data))
        }
        Action::Custom => {
            let domain = valid_domain(&svc.label)?;
            let alias = valid_domain(&svc.custom_input)?;
            let before = acct.aliases(sys, &domain);
            let mut aliases = before.clone();
            match svc.custom_action.as_str() {
                "add-domain" => {
                    if alias == domain || alias == format!("www.{domain}") || aliases.contains(&alias) {
                        return Err(say("{} already belongs to this account", &[&alias]));
                    }
                    if let Some(other) = domain_owner(sys, &acct, &alias) {
                        return Err(say("The domain {} is already in use on this server ({})", &[&alias, &other]));
                    }
                    aliases.push(alias.clone());
                }
                "remove-domain" => {
                    if !aliases.contains(&alias) {
                        return Err(say("{} is not an additional domain of this account", &[&alias]));
                    }
                    if mail::addresses(sys, cfg, user).iter().any(|a| a.ends_with(&format!("@{alias}"))) {
                        return Err(say("{} still has mail addresses. Remove them first.", &[&alias]));
                    }
                    aliases.retain(|a| *a != alias);
                }
                other => bail!("unknown action \"{other}\""),
            }
            // The site has to answer for a new name before Let's Encrypt can check it.
            let conf = acct.site_with(sys, &domain, &aliases, false);
            acct.publish(sys, Some(conf), true)?;
            if conf_has_tls(sys, &acct) && !acct.certificate(sys, &domain, &aliases, true)? && aliases.len() > before.len() {
                // Without a certificate for it the name would only show browser warnings: take it back.
                let conf = acct.site_with(sys, &domain, &before, false);
                acct.publish(sys, Some(conf), true)?;
                return Err(say("Let's Encrypt could not verify {}. Point the domain at this server first, then add it again.", &[&alias]));
            }
            // shortcut: if re-issuing fails after a removal the old certificate stays and still names the
            // removed domain; certbot's renewal will complain until a later add/remove re-issues it.
            let mut data = if svc.data.is_object() { svc.data.clone() } else { json!({}) };
            data["_actions"] = offered_actions(cfg);
            if aliases.is_empty() {
                data.as_object_mut().map(|d| d.remove("Additional domains"));
            } else {
                data["Additional domains"] = json!(aliases.join(", "));
            }
            Ok(Some(data))
        }
        Action::Terminate => {
            // Works without a valid domain and on half-created accounts, so cleanup never gets stuck.
            // The domain comes from our own vhost, not from the request: a repeated terminate must
            // not delete a certificate that by now belongs to the domain's next account.
            let served = sys.read(&acct.vhost).and_then(|conf| served_domain(&conf).map(str::to_owned));
            acct.schedule(sys, None)?;
            mail::forget(sys, cfg, user)?;
            acct.publish(sys, None, false)?;
            if let Some(domain) = served.filter(|_| !cfg.certbot_email.is_empty()) {
                sys.check("certbot", &["delete", "--non-interactive", "--cert-name", &domain])?;
            }
            if sys.check("id", &["-u", user])? {
                sys.check("pkill", &["-KILL", "-u", user])?;
                sys.run("userdel", &["--remove", user], "")?;
            }
            acct.sql(sys, &format!("DROP DATABASE IF EXISTS `{user}`;\nDROP USER IF EXISTS '{user}'@'localhost';\n"))?;
            Ok(None)
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::system::Fake;

    pub fn config() -> Config {
        Config {
            web_root: "/var/www".into(),
            nginx_dir: "/etc/nginx/sites-enabled".into(),
            nginx_user: "www-data".into(),
            nginx_reload: "systemctl reload nginx".into(),
            php_pool_dir: "/etc/php/fpm/pool.d".into(),
            php_socket_dir: "/run/php".into(),
            php_reload: "systemctl reload php-fpm".into(),
            public_host: "web1.example.net".into(),
            mysql: String::new(),
            mysqldump: "mysqldump".into(),
            quota_filesystem: String::new(),
            cron_dir: "/etc/cron.d".into(),
            certbot_email: String::new(),
            http2: String::new(),
            cert_dir: "/etc/letsencrypt/live".into(),
            mail_dir: String::new(),
            mail_update: "postmap-all".into(),
        }
    }

    fn svc(id: i64, label: &str) -> ServiceCtx {
        ServiceCtx {
            service_id: id,
            module: "http:panel".into(),
            client_id: 1,
            client_email: "a@b.c".into(),
            client_name: "A".into(),
            product: "Web".into(),
            label: label.into(),
            config: json!({}),
            data: json!({}),
            custom_action: String::new(),
            custom_input: String::new(),
            language: String::new(),
        }
    }

    const VHOST: &str = "/etc/nginx/sites-enabled/webnoobs-wn7.conf";
    const POOL: &str = "/etc/php/fpm/pool.d/webnoobs-wn7.conf";

    #[test]
    fn domains() {
        assert_eq!(valid_domain(" Example.ORG. ").unwrap(), "example.org");
        assert_eq!(valid_domain("xn--mller-kva.de").unwrap(), "xn--mller-kva.de");
        for bad in [
            "", "localhost", "a..b", "-a.de", "a-.de", "a b.de", "a.de;", "a.de\n}", "müller.de", "a.de/x",
            "$host.de", "*.a.de", &format!("{}.de", "a".repeat(64)),
        ] {
            assert!(valid_domain(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn passwords_are_long_and_differ() {
        let (a, b) = (password().unwrap(), password().unwrap());
        assert_eq!(a.len(), 20);
        assert_ne!(a, b);
    }

    #[test]
    fn full_lifecycle() {
        let (mut sys, cfg) = (Fake::default(), config());

        let data = apply(&mut sys, &cfg, Action::Create, &svc(7, "Example.org")).unwrap().unwrap();
        assert_eq!(data["User"], "wn7");
        assert_eq!(data["SFTP"], "sftp://wn7@web1.example.net");
        assert_eq!(data["Password"].as_str().unwrap().len(), 20);

        let mut with_data = svc(7, "example.org");
        with_data.data = data.clone();
        let renewed = apply(&mut sys, &cfg, Action::Password, &with_data).unwrap().unwrap();
        assert_ne!(renewed["Password"], data["Password"]);
        assert_eq!(renewed["Domain"], "example.org", "the rest of the data is kept");
        assert_eq!(sys.log.pop().unwrap(), "chpasswd ");
        assert_eq!(
            sys.log,
            [
                "groupadd --force webnoobs",
                "useradd --create-home --home-dir /var/www/wn7 --shell /usr/sbin/nologin --groups webnoobs wn7",
                "chpasswd ",
                "mkdir -p /var/www/wn7/public",
                "chown -R wn7:wn7 /var/www/wn7",
                "chmod 750 /var/www/wn7",
                "usermod --append --groups wn7 www-data",
                "nginx -t",
                "sh -c systemctl reload php-fpm",
                "sh -c systemctl reload nginx",
            ]
        );
        let vhost = &sys.files[VHOST];
        assert!(vhost.contains("server_name example.org www.example.org;"));
        assert!(vhost.contains("root /var/www/wn7/public;"));
        assert!(vhost.contains("fastcgi_pass unix:/run/php/webnoobs-wn7.sock;"));
        assert!(vhost.contains("client_max_body_size 64m;") && vhost.contains("upload_max_filesize=64M\npost_max_size=64M\";"));
        assert!(vhost.contains("location / { try_files $uri $uri/ /index.php?$args; }"));
        assert!(vhost.contains("location ~ /\\.(?!well-known/) { return 404; }\n    location / {"));
        let pool = &sys.files[POOL];
        assert!(pool.contains("user = wn7") && pool.contains("open_basedir] = /var/www/wn7:/tmp"));
        assert!(sys.files.contains_key("/var/www/wn7/public/index.html"));

        // Repeating create is harmless: no second useradd.
        sys.log.clear();
        apply(&mut sys, &cfg, Action::Create, &svc(7, "example.org")).unwrap();
        assert!(!sys.log.iter().any(|l| l.starts_with("useradd")));

        // The same domain can't be given to a second account.
        let err = apply(&mut sys, &cfg, Action::Create, &svc(8, "example.org")).unwrap_err();
        assert!(err.to_string().contains("already in use"), "{err}");
        assert!(!sys.users.contains("wn8"));

        apply(&mut sys, &cfg, Action::Suspend, &svc(7, "example.org")).unwrap();
        assert!(sys.files[VHOST].contains("return 503") && !sys.files[VHOST].contains("root "));
        assert!(!sys.files.contains_key(POOL), "no PHP while suspended");
        assert!(sys.log.contains(&"usermod --lock --expiredate 1 wn7".to_string()));

        apply(&mut sys, &cfg, Action::Unsuspend, &svc(7, "example.org")).unwrap();
        assert!(sys.files[VHOST].contains("root /var/www/wn7/public;") && sys.files.contains_key(POOL));

        apply(&mut sys, &cfg, Action::Terminate, &svc(7, "")).unwrap();
        assert!(!sys.files.contains_key(VHOST) && !sys.files.contains_key(POOL));
        assert!(!sys.users.contains("wn7"));
        apply(&mut sys, &cfg, Action::Terminate, &svc(7, "")).unwrap(); // again: nothing left, no error
    }

    #[test]
    fn scheduled_task() {
        const CRON: &str = "/etc/cron.d/webnoobs-wn7";
        let (mut sys, cfg) = (Fake::default(), config());
        let custom = |sys: &mut Fake, id: i64, label: &str, action: &str, input: &str, data: &Value| {
            let mut s = svc(id, label);
            (s.custom_action, s.custom_input, s.data) = (action.into(), input.into(), data.clone());
            apply(sys, &cfg, Action::Custom, &s)
        };
        let data = apply(&mut sys, &cfg, Action::Create, &svc(7, "example.org")).unwrap().unwrap();
        let set = custom(&mut sys, 7, "example.org", "set-cron", " */15  * * * *   php public/cron.php --all ", &data).unwrap().unwrap();
        assert_eq!(set["Scheduled task"], "*/15 * * * * php public/cron.php --all");
        assert!(sys.files[CRON].ends_with("\n*/15 * * * * wn7 cd /var/www/wn7 && php public/cron.php --all\n"), "{}", sys.files[CRON]);
        // Nothing that is not a schedule plus a command on one line gets into root's cron file.
        for bad in ["", "* * * * *", "* * * * php x.php", "@reboot x x x x sh", "* * * * * date +%s", "* * * * * a\n* * * * * root id", "*/5 * * $(id) * x", "a b c d e f"] {
            assert!(custom(&mut sys, 7, "example.org", "set-cron", bad, &data).is_err(), "{bad}");
        }
        assert_eq!(sys.files[CRON].lines().count(), 4, "refused tasks change nothing");

        // A suspended account runs nothing; unsuspending brings the task back from the service's data.
        let mut service = svc(7, "example.org");
        service.data = set.clone();
        apply(&mut sys, &cfg, Action::Suspend, &service).unwrap();
        assert!(!sys.files.contains_key(CRON));
        apply(&mut sys, &cfg, Action::Unsuspend, &service).unwrap();
        assert!(sys.files[CRON].contains("php public/cron.php --all"));
        let removed = custom(&mut sys, 7, "example.org", "remove-cron", "", &set).unwrap().unwrap();
        assert!(removed.get("Scheduled task").is_none() && !sys.files.contains_key(CRON));
        custom(&mut sys, 7, "example.org", "set-cron", "0 3 * * * true", &data).unwrap();
        apply(&mut sys, &cfg, Action::Terminate, &service).unwrap();
        assert!(!sys.files.contains_key(CRON), "a terminated account leaves no task behind");
    }

    #[test]
    fn disk_usage_is_measured_on_request() {
        let (mut sys, cfg) = (Fake::default(), config());
        let data = apply(&mut sys, &cfg, Action::Create, &svc(7, "example.org")).unwrap().unwrap();
        // What du would have written.
        sys.files.insert("/run/webnoobs-usage-wn7".into(), "123\n".into());
        let mut usage = svc(7, "example.org");
        (usage.custom_action, usage.data) = ("usage".into(), data);
        let measured = apply(&mut sys, &cfg, Action::Custom, &usage).unwrap().unwrap();
        assert_eq!((measured["Disk usage"].as_str(), measured["User"].as_str()), (Some("123 MB"), Some("wn7")));
        assert!(!sys.files.contains_key("/run/webnoobs-usage-wn7"));
        assert!(sys.log.iter().any(|l| l.contains("du -sm") && l.ends_with("/var/www/wn7 /run/webnoobs-usage-wn7")), "{:?}", sys.log);
    }

    /// Every message `say` is given has its German text, and readers of German get it.
    #[test]
    fn clients_read_errors_in_their_language() {
        let source = include_str!("hosting.rs");
        for call in source.split("say(\"").skip(1) {
            let english = call.split("\", &[").next().unwrap().replace("\\\"", "\"");
            if !english.contains('\n') {
                assert!(GERMAN.iter().any(|(en, _)| *en == english), "no German text for: {english}");
            }
        }
        let (mut sys, cfg) = (Fake::default(), config());
        let mut order = svc(7, "kein domain");
        assert!(apply(&mut sys, &cfg, Action::Create, &order).unwrap_err().to_string().contains("is not a valid domain"));
        order.language = "de-du".into();
        assert_eq!(apply(&mut sys, &cfg, Action::Create, &order).unwrap_err().to_string(), "„kein domain“ ist keine gültige Domain (erwartet wird z. B. example.org)");
    }

    #[test]
    fn disk_quota_follows_the_plan() {
        let (mut sys, mut cfg) = (Fake::default(), config());
        let mut order = svc(7, "example.org");
        order.config = json!({ "disk_mb": 500 });
        assert!(apply(&mut sys, &cfg, Action::Create, &order).unwrap().unwrap().get("Disk space").is_none(), "off without a quota filesystem");
        assert!(!sys.log.iter().any(|l| l.starts_with("setquota")));

        cfg.quota_filesystem = "/var/www".into();
        let data = apply(&mut sys, &cfg, Action::Create, &order).unwrap().unwrap();
        assert_eq!(data["Disk space"], "500 MB");
        assert!(sys.log.contains(&"setquota -u wn7 512000 512000 0 0 /var/www".to_string()), "{:?}", sys.log);

        // A plan change sets the new plan's limit; a plan without one lifts it. The rest of the data stays.
        order.data = data;
        order.config = json!({ "disk_mb": 2000 });
        let bigger = apply(&mut sys, &cfg, Action::Change, &order).unwrap().unwrap();
        assert_eq!((bigger["Disk space"].as_str(), bigger["User"].as_str()), (Some("2000 MB"), Some("wn7")));
        assert_eq!(sys.log.last().unwrap(), "setquota -u wn7 2048000 2048000 0 0 /var/www");
        order.config = json!({});
        assert!(apply(&mut sys, &cfg, Action::Change, &order).unwrap().unwrap().get("Disk space").is_none());
        assert_eq!(sys.log.last().unwrap(), "setquota -u wn7 0 0 0 0 /var/www");
    }

    #[test]
    fn sites_of_an_older_agent_are_rewritten_at_start() {
        let (mut sys, cfg) = (Fake::default(), config());
        apply(&mut sys, &cfg, Action::Create, &svc(7, "example.org")).unwrap();
        apply(&mut sys, &cfg, Action::Create, &svc(8, "other.org")).unwrap();
        apply(&mut sys, &cfg, Action::Suspend, &svc(8, "other.org")).unwrap();
        let (now7, now8) = (sys.files[VHOST].clone(), sys.files[&VHOST.replace("wn7", "wn8")].clone());
        let before = sys.log.len();
        refresh_sites(&mut sys, &cfg).unwrap();
        assert_eq!(sys.log[before..], ["nginx -t"], "nothing to rewrite");

        // What an older agent wrote: no upload size, another head line.
        let (old7, old8) = (now7.replace("    client_max_body_size 64m;\n", ""), now8.replace("Changes are overwritten.", "Old."));
        assert!(old7 != now7 && old8 != now8);
        sys.files.insert(VHOST.into(), old7.clone());
        sys.files.insert(VHOST.replace("wn7", "wn8"), old8);
        refresh_sites(&mut sys, &cfg).unwrap();
        assert_eq!(sys.files[VHOST], now7);
        assert_eq!(sys.files[&VHOST.replace("wn7", "wn8")], now8, "a suspended site stays suspended");

        // With nginx broken already, nothing is touched (a rejected vhost would be removed).
        sys.files.insert(VHOST.into(), old7.clone());
        sys.nginx_broken = true;
        assert!(refresh_sites(&mut sys, &cfg).is_err());
        assert_eq!(sys.files[VHOST], old7);
    }

    #[test]
    fn rejected_config_is_rolled_back() {
        let (mut sys, cfg) = (Fake { nginx_broken: true, ..Fake::default() }, config());
        let err = apply(&mut sys, &cfg, Action::Create, &svc(7, "example.org")).unwrap_err();
        assert!(format!("{err:#}").contains("rejected"));
        assert!(!sys.files.contains_key(VHOST), "a vhost nginx rejects must not stay");
    }

    #[test]
    fn databases_and_https() {
        let (mut sys, mut cfg) = (Fake::default(), config());
        cfg.mysql = "mysql".into();
        cfg.certbot_email = "admin@example.net".into();

        // The domain does not point here yet: the site starts on plain HTTP.
        let data = apply(&mut sys, &cfg, Action::Create, &svc(7, "example.org")).unwrap().unwrap();
        assert_eq!((&data["Database"], &data["Database user"], &data["Database host"]), (&json!("wn7"), &json!("wn7"), &json!("localhost")));
        assert_ne!(data["Database password"], data["Password"]);
        assert!(sys.sql.contains("CREATE DATABASE IF NOT EXISTS `wn7`;") && sys.sql.contains("GRANT ALL PRIVILEGES ON `wn7`.* TO 'wn7'@'localhost';"));
        assert!(!sys.files[VHOST].contains("listen 443"));
        assert_eq!(sys.log.iter().filter(|l| l.starts_with("certbot certonly")).count(), 2, "with www, then without");

        // Later it does, and the hourly retry switches the site to HTTPS.
        sys.certbot_ok = true;
        retry_certificates(&mut sys, &cfg).unwrap();
        let vhost = &sys.files[VHOST];
        assert!(vhost.contains("listen 443 ssl;") && vhost.contains("ssl_certificate /etc/letsencrypt/live/example.org/fullchain.pem;"));
        assert!(vhost.contains("return 301 https://$host$request_uri;") && vhost.contains("location /.well-known/acme-challenge/ { root /var/www/wn7/public; }"));
        assert_eq!(vhost.matches("server_name example.org www.example.org;").count(), 2);
        let before = sys.log.len();
        retry_certificates(&mut sys, &cfg).unwrap();
        assert_eq!(sys.log.len(), before, "nothing to do once every site has its certificate");

        // HTTP/2 in the syntax the operator's nginx takes; a restarted agent brings the sites along.
        assert!(!sys.files[VHOST].contains("http2"));
        for (setting, line) in [("listen", "    listen [::]:443 ssl http2;\n    server_name"), ("on", "    listen [::]:443 ssl;\n    http2 on;\n    server_name")] {
            cfg.http2 = setting.into();
            refresh_sites(&mut sys, &cfg).unwrap();
            assert!(sys.files[VHOST].contains(line), "{}", sys.files[VHOST]);
            assert_eq!(sys.files[VHOST].matches("http2").count(), if setting == "on" { 1 } else { 2 }, "not on the port 80 server");
        }
        cfg.http2 = String::new();
        refresh_sites(&mut sys, &cfg).unwrap();

        apply(&mut sys, &cfg, Action::Suspend, &svc(7, "example.org")).unwrap();
        assert!(sys.files[VHOST].contains("listen 443 ssl;") && sys.files[VHOST].contains("return 503"));
        assert!(sys.sql.ends_with("ALTER USER IF EXISTS 'wn7'@'localhost' ACCOUNT LOCK;\n"));
        apply(&mut sys, &cfg, Action::Unsuspend, &svc(7, "example.org")).unwrap();
        assert!(sys.sql.ends_with("ACCOUNT UNLOCK;\n"));

        // Terminating removes database and certificate; a repeat must not touch the certificate
        // that by then belongs to the domain's next owner.
        apply(&mut sys, &cfg, Action::Terminate, &svc(7, "example.org")).unwrap();
        assert!(sys.sql.ends_with("DROP DATABASE IF EXISTS `wn7`;\nDROP USER IF EXISTS 'wn7'@'localhost';\n"));
        assert!(!sys.files.contains_key("/etc/letsencrypt/live/example.org/fullchain.pem"));
        apply(&mut sys, &cfg, Action::Create, &svc(8, "example.org")).unwrap();
        assert!(sys.files["/etc/nginx/sites-enabled/webnoobs-wn8.conf"].contains("listen 443 ssl;"));
        apply(&mut sys, &cfg, Action::Terminate, &svc(7, "example.org")).unwrap();
        assert!(sys.files.contains_key("/etc/letsencrypt/live/example.org/fullchain.pem"));
    }

    #[test]
    fn mailboxes() {
        let (mut sys, mut cfg) = (Fake::default(), config());
        let custom = |sys: &mut Fake, cfg: &Config, id: i64, label: &str, action: &str, input: &str, data: &Value| {
            let mut s = svc(id, label);
            (s.custom_action, s.custom_input, s.data) = (action.into(), input.into(), data.clone());
            apply(sys, cfg, Action::Custom, &s)
        };
        let data = apply(&mut sys, &cfg, Action::Create, &svc(7, "example.org")).unwrap().unwrap();
        assert!(!data["_actions"].to_string().contains("mailbox") && custom(&mut sys, &cfg, 7, "example.org", "add-mailbox", "info@example.org", &data).is_err(), "a server without mail offers none");

        cfg.mail_dir = "/etc/webnoobs-mail".into();
        apply(&mut sys, &cfg, Action::Create, &svc(8, "other.org")).unwrap();
        let data = custom(&mut sys, &cfg, 7, "example.org", "add-mailbox", " Info@Example.org ", &data).unwrap().unwrap();
        let password = data["info@example.org"].as_str().unwrap().to_owned();
        assert!(password.len() == 20 && data["Mail server (user name: the address)"] == "web1.example.net, IMAP 993, SMTP 587" && data["User"] == "wn7");
        assert!(data["_actions"].to_string().contains("remove-mailbox"));
        let file = |sys: &Fake, name: &str| sys.files.get(&format!("/etc/webnoobs-mail/{name}")).cloned().unwrap_or_default();
        assert_eq!(file(&sys, "private/passwd"), format!("info@example.org:{{SHA512-CRYPT}}$6$salt${password}\n"));
        assert_eq!(file(&sys, "users"), "info@example.org::wn7:wn7::/var/www/wn7/mail/example.org/info\n");
        assert_eq!((file(&sys, "mailboxes"), file(&sys, "domains")), ("info@example.org info@example.org\n".into(), "example.org OK\n".into()));
        assert!(sys.log.iter().any(|l| l == "mkdir -p -m 700 /etc/webnoobs-mail/private") && sys.log.last().unwrap() == "sh -c postmap-all");
        assert!(!sys.log.iter().any(|l| l.contains(&password)) && !sys.files.contains_key("/run/webnoobs-hash-wn7"), "the password leaves no trace");

        // Only plain addresses at the account's own domains, each once.
        for bad in ["info@example.org", "info@other.org", "info", "@example.org", "a b@example.org", "../x@example.org", ".a@example.org", "a..b@example.org", "-rf@example.org", "a@b@example.org", "ä@example.org", "x:y@example.org"] {
            assert!(custom(&mut sys, &cfg, 7, "example.org", "add-mailbox", bad, &data).is_err(), "{bad}");
        }
        assert!(custom(&mut sys, &cfg, 8, "other.org", "remove-mailbox", "info@example.org", &data).is_err(), "another account's mailbox is out of reach");
        assert!(custom(&mut sys, &cfg, 8, "other.org", "new-mailbox-password", "info@example.org", &data).is_err());

        // An additional domain can have mailboxes, and cannot go while it has some.
        let data = custom(&mut sys, &cfg, 7, "example.org", "add-domain", "shop.example.com", &data).unwrap().unwrap();
        let data = custom(&mut sys, &cfg, 7, "example.org", "add-mailbox", "hi@shop.example.com", &data).unwrap().unwrap();
        custom(&mut sys, &cfg, 8, "other.org", "add-mailbox", "post@other.org", &json!({})).unwrap();
        assert_eq!(file(&sys, "domains"), "example.org OK\nother.org OK\nshop.example.com OK\n");
        assert!(file(&sys, "users").contains("post@other.org::wn8:wn8::/var/www/wn8/mail/other.org/post\n"));
        let err = custom(&mut sys, &cfg, 7, "example.org", "remove-domain", "shop.example.com", &data).unwrap_err();
        assert!(err.to_string().contains("still has mail addresses"), "{err}");

        // A forwarding address passes its mail on; it is no mailbox, and nothing odd gets into Postfix's table.
        let data = custom(&mut sys, &cfg, 7, "example.org", "add-forward", "Sales@example.org  Kim@Elsewhere.test", &data).unwrap().unwrap();
        assert_eq!(data["sales@example.org"], "→ kim@elsewhere.test");
        assert!(file(&sys, "forwards").contains("sales@example.org kim@elsewhere.test\n"));
        assert!(!file(&sys, "mailboxes").contains("sales@") && !file(&sys, "private/passwd").contains("sales@") && !file(&sys, "users").contains("sales@"));
        for bad in ["sales@example.org a@b.de", "info@example.org a@b.de", "x@example.org", "x@example.org x@example.org", "x@example.org a@b.de,c@d.de", "x@example.org a@b.de c@d.de", "x@example.org a@b", "x@other.org a@b.de", "x@example.org \"a b\"@c.de"] {
            assert!(custom(&mut sys, &cfg, 7, "example.org", "add-forward", bad, &data).is_err(), "{bad}");
        }
        assert!(custom(&mut sys, &cfg, 7, "example.org", "new-mailbox-password", "sales@example.org", &data).is_err(), "a forwarding address has no password");
        // A catch-all takes the rest of a domain; mailboxes keep their own mail.
        let all = custom(&mut sys, &cfg, 7, "example.org", "add-forward", "*@Example.org info@example.org", &data).unwrap().unwrap();
        assert_eq!(all["*@example.org"], "→ info@example.org");
        assert!(file(&sys, "forwards").contains("\n@example.org info@example.org\n") && file(&sys, "forwards").contains("info@example.org info@example.org\n"));
        assert!(custom(&mut sys, &cfg, 7, "example.org", "add-forward", "*@other.org info@example.org", &data).is_err());
        assert!(custom(&mut sys, &cfg, 7, "example.org", "add-mailbox", "*@example.org", &data).is_err());
        custom(&mut sys, &cfg, 7, "example.org", "remove-mailbox", "*@example.org", &all).unwrap();
        assert!(!file(&sys, "forwards").contains("\n@example.org"));
        assert!(custom(&mut sys, &cfg, 7, "example.org", "add-mailbox", "sales@example.org", &data).is_err());
        let data = custom(&mut sys, &cfg, 7, "example.org", "remove-mailbox", "sales@example.org", &data).unwrap().unwrap();
        assert!(data.get("sales@example.org").is_none() && !file(&sys, "forwards").contains("sales@"));

        // A new password replaces the old one; the other mailbox keeps its own.
        let renewed = custom(&mut sys, &cfg, 7, "example.org", "new-mailbox-password", "info@example.org", &data).unwrap().unwrap();
        assert!(renewed["info@example.org"] != data["info@example.org"] && renewed["hi@shop.example.com"] == data["hi@shop.example.com"]);
        assert!(!file(&sys, "private/passwd").contains(&password) && file(&sys, "private/passwd").contains(renewed["info@example.org"].as_str().unwrap()));
        assert!(custom(&mut sys, &cfg, 7, "example.org", "new-mailbox-password", "nobody@example.org", &data).is_err());

        // Suspended: mail still comes in, nobody logs in. The other account is not touched.
        apply(&mut sys, &cfg, Action::Suspend, &svc(7, "example.org")).unwrap();
        assert!(!file(&sys, "private/passwd").contains("example.org:") && file(&sys, "private/passwd").contains("post@other.org:"));
        assert!(file(&sys, "mailboxes").contains("info@example.org info@example.org") && file(&sys, "users").contains("hi@shop.example.com:"));
        apply(&mut sys, &cfg, Action::Unsuspend, &svc(7, "example.org")).unwrap();
        assert!(file(&sys, "private/passwd").contains("info@example.org:") && !file(&sys, "private/wn7").contains("suspended"));

        // Removing deletes the mail as the account's own user.
        let data = custom(&mut sys, &cfg, 7, "example.org", "remove-mailbox", "hi@shop.example.com", &renewed).unwrap().unwrap();
        assert!(data.get("hi@shop.example.com").is_none() && data.get("info@example.org").is_some());
        assert_eq!(sys.log.last().unwrap(), "runuser -u wn7 -- rm -rf -- /var/www/wn7/mail/shop.example.com/hi");
        assert!(!file(&sys, "mailboxes").contains("shop.example.com") && !file(&sys, "domains").contains("shop.example.com"));
        custom(&mut sys, &cfg, 7, "example.org", "remove-domain", "shop.example.com", &data).unwrap();

        // A terminated account leaves no mailbox behind.
        apply(&mut sys, &cfg, Action::Terminate, &svc(7, "example.org")).unwrap();
        assert!(!sys.files.contains_key("/etc/webnoobs-mail/private/wn7"));
        assert_eq!((file(&sys, "mailboxes"), file(&sys, "domains")), ("post@other.org post@other.org\n".into(), "other.org OK\n".into()));
    }

    #[test]
    fn additional_domains() {
        let (mut sys, mut cfg) = (Fake { certbot_ok: true, ..Fake::default() }, config());
        cfg.certbot_email = "admin@example.net".into();
        cfg.mysql = "mysql".into();
        let custom = |sys: &mut Fake, id: i64, label: &str, action: &str, input: &str, data: &Value| {
            let mut s = svc(id, label);
            (s.custom_action, s.custom_input, s.data) = (action.into(), input.into(), data.clone());
            apply(sys, &cfg, Action::Custom, &s)
        };

        let data = apply(&mut sys, &cfg, Action::Create, &svc(7, "example.org")).unwrap().unwrap();
        assert_eq!(data["_actions"][0]["name"], "add-domain");
        apply(&mut sys, &cfg, Action::Create, &svc(8, "other.org")).unwrap();

        let data = custom(&mut sys, 7, "example.org", "add-domain", "Shop.Example.com", &data).unwrap().unwrap();
        assert_eq!(data["Additional domains"], "shop.example.com");
        assert_eq!(data["User"], "wn7", "the rest of the data is kept");
        assert_eq!(sys.files[VHOST].matches("server_name example.org www.example.org shop.example.com;").count(), 2);
        assert!(sys.log.iter().any(|l| l.contains("--renew-with-new-domains -d example.org -d shop.example.com")));

        // Names that are taken, here or by another account (also as its www twin), are refused.
        for (id, label, taken) in [(7, "example.org", "shop.example.com"), (7, "example.org", "www.example.org"), (8, "other.org", "shop.example.com"), (8, "other.org", "www.example.org"), (7, "example.org", "www.other.org")] {
            assert!(custom(&mut sys, id, label, "add-domain", taken, &data).is_err(), "{taken} for wn{id}");
        }
        assert!(custom(&mut sys, 7, "example.org", "add-domain", "bad;name", &data).is_err());
        assert!(custom(&mut sys, 7, "example.org", "format-disk", "a.de", &data).is_err());

        // Backups are made and unpacked by the account's own user; only real backup names are accepted.
        let backed_up = custom(&mut sys, 7, "example.org", "backup", "", &data).unwrap().unwrap();
        assert!(sys.log.iter().any(|l| l.starts_with("sh -c set -e; tmp=$(mktemp)") && l.ends_with("sh wn7 /var/www/wn7")), "{:?}", sys.log);
        assert!(sys.log.last().unwrap().starts_with("runuser -u wn7 -- sh -c set -e; umask 077;"));
        assert_eq!(backed_up["Backups"], "");
        sys.files.insert("/var/www/wn7/backups/site-20260131-235959.tar.gz".into(), String::new());
        sys.files.insert("/var/www/wn7/backups/notes.txt".into(), String::new());
        let backed_up = custom(&mut sys, 7, "example.org", "backup", "", &data).unwrap().unwrap();
        assert_eq!(backed_up["Backups"], "site-20260131-235959.tar.gz");
        for bad in ["", "notes.txt", "site-20260131-235959.tar.gz; rm -rf /", "../site-20260131-235959.tar.gz", "site-20990101-000000.tar.gz"] {
            assert!(custom(&mut sys, 7, "example.org", "restore-backup", bad, &data).is_err(), "{bad}");
        }
        custom(&mut sys, 7, "example.org", "restore-backup", "site-20260131-235959.tar.gz", &data).unwrap();
        let import = sys.log.last().unwrap();
        assert!(import.starts_with("runuser -u wn7 -- sh -c read -r MYSQL_PWD;") && import.contains("mysql -u \"$2\" \"$2\" < database.sql"), "{import}");
        assert!(!import.contains(data["Database password"].as_str().unwrap()), "the password is not in the process list");

        // A new database password leaves everything else alone.
        let renewed = custom(&mut sys, 7, "example.org", "new-database-password", "", &data).unwrap().unwrap();
        assert_ne!(renewed["Database password"], data["Database password"]);
        assert_eq!((&renewed["Password"], &renewed["Additional domains"]), (&data["Password"], &data["Additional domains"]));
        assert!(sys.sql.contains(&format!("ALTER USER 'wn7'@'localhost' IDENTIFIED BY '{}';", renewed["Database password"].as_str().unwrap())));

        // Suspending and unsuspending keeps them.
        apply(&mut sys, &cfg, Action::Suspend, &svc(7, "example.org")).unwrap();
        apply(&mut sys, &cfg, Action::Unsuspend, &svc(7, "example.org")).unwrap();
        assert!(sys.files[VHOST].contains("shop.example.com;") && sys.files[VHOST].contains("root /var/www/wn7/public;"));

        // A domain Let's Encrypt cannot verify is not added.
        sys.certbot_ok = false;
        let err = custom(&mut sys, 7, "example.org", "add-domain", "nodns.example.com", &data).unwrap_err();
        assert!(err.to_string().contains("Point the domain at this server first"), "{err}");
        assert!(!sys.files[VHOST].contains("nodns.example.com"));

        sys.certbot_ok = true;
        assert!(custom(&mut sys, 7, "example.org", "remove-domain", "nodns.example.com", &data).is_err());
        let data = custom(&mut sys, 7, "example.org", "remove-domain", "shop.example.com", &data).unwrap().unwrap();
        assert!(data.get("Additional domains").is_none() && !sys.files[VHOST].contains("shop.example.com"));
        custom(&mut sys, 8, "other.org", "add-domain", "shop.example.com", &data).unwrap();
    }

    #[test]
    fn without_php_scripts_are_not_served() {
        let (mut sys, mut cfg) = (Fake::default(), config());
        cfg.php_pool_dir = String::new();
        cfg.php_reload = String::new();
        apply(&mut sys, &cfg, Action::Create, &svc(7, "example.org")).unwrap();
        assert!(sys.files[VHOST].contains("location ~ \\.php$ { return 404; }"));
        assert!(!sys.files.keys().any(|p| p.contains("pool.d")));
    }
}
