//! What the actions mean for a web hosting account.
//!
//! Account `wn<service id>` owns `<web_root>/wn<id>` (mode 750; nginx reads it through the
//! account's group), an nginx vhost for the ordered domain and, where configured, its own
//! PHP-FPM pool running as that user, a database of the same name and a Let's Encrypt certificate.

use crate::mail;
use crate::system::System;
use anyhow::{bail, Context, Result};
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
    /// Shell command that prints a name's DNS TXT records, each in double quotes; the name is
    /// appended. Empty = domains are taken on trust (only where the operator enters them all).
    pub txt_lookup: String,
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
    /// Failing is normal while the domain does not point at this server yet; `retry_certificate`
    /// tries again later.
    /// `reissue` asks again although there is one, because the set of domains changed.
    fn certificate(&self, sys: &mut impl System, domain: &str, aliases: &[String], reissue: bool) -> Result<bool> {
        if self.cfg.certbot_email.is_empty() {
            return Ok(false);
        }
        if !reissue && sys.read(&self.fullchain(domain)).is_some() {
            return Ok(true);
        }
        let www = format!("www.{domain}");
        sys.run("sh", &["-c", MAKE_ACME_ROOT, "sh", ACME_ROOT], "")?;
        let mut base = vec![
            "certonly", "--non-interactive", "--agree-tos", "--email", &self.cfg.certbot_email,
            "--webroot", "-w", ACME_ROOT, "--cert-name", domain, "--renew-with-new-domains", "-d", domain,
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
        // Goes into every server block. The web server may read every account's files, so a link in
        // one site's folder must not make it hand out another account's: it follows a link only to
        // a file of the link's owner. (Once per file at the top, nginx calls it a duplicate.)
        // Checked from the home directory on: the account can swap "public" itself for a link.
        let names = format!(
            "    server_name {domain} www.{domain}{};\n    disable_symlinks if_not_owner from={};\n",
            aliases.iter().map(|a| format!(" {a}")).collect::<String>(),
            self.home
        );
        let acme = format!("    location ^~ /.well-known/acme-challenge/ {{ root {ACME_ROOT}; }}\n");
        if !tls {
            // A suspended site answers everything with 503, so the line would do nothing there.
            let acme = if suspended { "" } else { acme.as_str() };
            return format!("{head}server {{\n    listen 80;\n    listen [::]:80;\n{names}{acme}{body}}}\n");
        }
        // Port 80 keeps answering Let's Encrypt's renewal checks and sends everyone else to HTTPS.
        // The syntax for HTTP/2 differs between nginx versions, so the operator says which one (HTTP2).
        let (on_listen, own_line) = match self.cfg.http2.as_str() {
            "on" => ("", "    http2 on;\n"),
            "listen" => (" http2", ""),
            _ => ("", ""),
        };
        format!(
            "{head}server {{\n    listen 80;\n    listen [::]:80;\n{names}{acme}    \
             location / {{ return 301 https://$host$request_uri; }}\n}}\n\
             server {{\n    listen 443 ssl{on_listen};\n    listen [::]:443 ssl{on_listen};\n{own_line}{names}    \
             ssl_certificate {dir}/{domain}/fullchain.pem;\n    ssl_certificate_key {dir}/{domain}/privkey.pem;\n{body}}}\n",
            dir = self.cfg.cert_dir,
        )
    }

    fn pool_conf(&self) -> String {
        let (user, nginx) = (&self.user, &self.cfg.nginx_user);
        format!(
            "; Managed by webnoobs-agent. Changes are overwritten.\n[webnoobs-{user}]\nuser = {user}\ngroup = {user}\n\
             listen = {}\nlisten.owner = {nginx}\nlisten.group = {nginx}\npm = ondemand\npm.max_children = 5\n\
             pm.process_idle_timeout = 30s\nphp_admin_value[open_basedir] = {home}\n\
             ; Temporary files in the account's own folder, not in the /tmp all accounts share: there\n\
             ; one account could read what another left, or plant the file another is about to run.\n\
             php_admin_value[upload_tmp_dir] = {home}/tmp\nphp_admin_value[sys_temp_dir] = {home}/tmp\nenv[TMPDIR] = {home}/tmp\n\
             ; The site's PHP errors, where its owner can read them (written with the owner's rights).\n\
             php_admin_flag[log_errors] = on\nphp_admin_value[error_log] = {home}/php-error.log\n\
             ; All pools share one cache of compiled scripts. Without the check a script another\n\
             ; account's visitor had compiled is handed out from it, past file rights and open_basedir.\n\
             php_admin_flag[opcache.validate_permission] = on\n\
             ; And no account empties that cache or lists what is in it.\n\
             php_admin_value[opcache.restrict_api] = /nonexistent\n",
            self.socket,
            home = self.home
        )
    }

    /// Writes vhost and pool, has nginx check the result and reloads. A vhost nginx rejects makes
    /// way for the one that was there before (for none, at a new site), so one bad account can't
    /// stop nginx from reloading for everyone and a failed change does not take a running site down.
    fn publish(&self, sys: &mut impl System, vhost: Option<String>, pool: bool) -> Result<()> {
        let pool_before = sys.read(&self.pool);
        if self.php() {
            if pool {
                // The folder the pool names for temporary files; made by the account itself, so
                // whatever lies at that path, only its own rights apply. Not being able to is the
                // account's own doing and no reason to keep the site down.
                sys.check("runuser", &["-u", &self.user, "--", "mkdir", "-p", "-m", "700", &format!("{}/tmp", self.home)])?;
                sys.write(&self.pool, &self.pool_conf())?;
            } else {
                sys.remove(&self.pool)?;
            }
        }
        let before = sys.read(&self.vhost);
        match vhost {
            Some(conf) => sys.write(&self.vhost, &conf)?,
            None => sys.remove(&self.vhost)?,
        }
        if let Err(e) = sys.run("nginx", &["-t"], "") {
            return Err(match before {
                Some(old) => {
                    sys.write(&self.vhost, &old)?;
                    e.context("nginx rejected the configuration; the site keeps the one it had")
                }
                None => {
                    sys.remove(&self.vhost)?;
                    e.context("nginx rejected the configuration; the vhost was removed again")
                }
            });
        }
        // PHP only when its pool changed, or is not what PHP runs (an earlier try wrote the
        // file and failed to reload): a reload ends the requests PHP is working on, every
        // account's, and a domain added or a certificate renewed changes nothing for PHP.
        let php = self.php() && (sys.read(&self.pool) != pool_before || sys.check("test", &["-S", &self.socket])? != pool);
        for reload in [Some(&self.cfg.php_reload).filter(|_| php), Some(&self.cfg.nginx_reload)].into_iter().flatten() {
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
/// Where certbot puts the files Let's Encrypt asks for. Root's own folder, not the site's:
/// certbot runs as root and creates folders there, and a client can plant links in their own.
const ACME_ROOT: &str = "/var/lib/webnoobs/acme";

pub fn valid_domain(input: &str) -> Result<String> {
    let domain = input.trim().trim_end_matches('.').to_ascii_lowercase();
    let label_ok = |l: &str| {
        (1..=63).contains(&l.len())
            && l.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !l.starts_with('-')
            && !l.ends_with('-')
    };
    // No top-level domain is a number: that is an IP address.
    let numeric = domain.rsplit('.').next().is_some_and(|tld| tld.bytes().all(|b| b.is_ascii_digit()));
    if domain.len() > 253 || domain.split('.').count() < 2 || !domain.split('.').all(label_ok) || numeric {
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
    // Block soft and hard limit alike. Files too: empty ones take no blocks, and enough of them
    // leave the filesystem without room for anybody's next file.
    // shortcut: 200 files per MB for every plan, make it a product setting when a host asks for another ratio.
    let files = (mb * 200).to_string();
    sys.run("setquota", &["-u", user, &kb, &kb, &files, &files, &cfg.quota_filesystem], "").context("setting the disk quota")?;
    Ok((mb > 0).then(|| format!("{mb} MB")))
}

/// Run as the account's user in its home directory ($1): packs everything but the backups
/// themselves and keeps the three newest. tar's exit status 1 only means a file changed meanwhile.
/// A backup that fails (the account is at its quota) leaves no half archive and no dump behind:
/// they would keep the account full, and uploads and mail delivery with it.
const BACKUP: &str = r#"set -e; umask 077; cd "$1"; mkdir -p backups
name="site-$(date +%Y%m%d-%H%M%S).tar.gz"
trap 'rm -f "backups/.$name.part" database.sql' EXIT
tar -czf "backups/.$name.part" --exclude=./backups . || [ $? -eq 1 ]
mv "backups/.$name.part" "backups/$name"; rm -f database.sql database-*.sql
ls -1 backups | grep -E '^site-[0-9]{8}-[0-9]{6}\.tar\.gz$' | sort -r | tail -n +4 | while read -r old; do rm -f "backups/$old"; done"#;

/// Removes what a failed backup or restore left of its working files, as the account itself.
const TIDY: &str = "cd \"$1\" && rm -f database.sql database-*.sql backups/.site-*.part";

/// Backup and restore put the database dump at `database.sql` in the home directory and remove
/// it afterwards. A file the client keeps under that name would be lost, so they are asked to
/// move it. Only ordinary files count: anything else there is nothing to lose.
fn dump_name_free(sys: &mut impl System, user: &str, home: &str) -> Result<()> {
    let free = "for file in \"$1\"/database.sql \"$1\"/database-*.sql; do [ ! -f \"$file\" ] || exit 1; done";
    if !sys.check("runuser", &["-u", user, "--", "sh", "-c", free, "sh", home])? {
        return Err(say("Your account has a file named database.sql (or database-….sql). Backups use that name and would replace it; please rename or move the file first.", &[]));
    }
    Ok(())
}

/// `site-20260131-235959.tar.gz` and nothing else: the name goes into a shell command.
fn backup_name(name: &str) -> bool {
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    name.strip_prefix("site-").and_then(|rest| rest.strip_suffix(".tar.gz")).and_then(|stamp| stamp.split_once('-')).is_some_and(|(day, time)| digits(day, 8) && digits(time, 6))
}

/// The account's backups, newest first.
fn backups(sys: &mut impl System, acct: &Account) -> Vec<String> {
    let dir = format!("{}/backups", acct.home);
    // The agent lists as root: a link put there would tell the account which backups another one has.
    if !sys.check("test", &["!", "-L", &dir]).unwrap_or(false) {
        return Vec::new();
    }
    let mut names: Vec<String> = sys.list(&dir).into_iter().filter(|name| backup_name(name)).collect();
    names.sort_by(|a, b| b.cmp(a));
    // Three are kept; an account that makes the folder unreadable for itself keeps more, and one
    // that fills it with files of such names would make the list (which billing stores and
    // sends back with every request) too big for any request to get through again.
    names.truncate(20);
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
    actions.push(json!({ "name": "set-ssh-key", "label": "Set SSH key for SFTP", "ask": "Public key, e.g. ssh-ed25519 AAAA... name (replaces the one before)" }));
    actions.push(json!({ "name": "remove-ssh-key", "label": "Remove SSH key" }));
    if !cfg.mysql.is_empty() {
        actions.push(json!({ "name": "new-database-password", "label": "New database password" }));
        actions.push(json!({ "name": "add-database", "label": "Add a database", "ask": "Name of a few letters and digits, e.g. shop" }));
        actions.push(json!({ "name": "remove-database", "label": "Remove a database with its content", "ask": "Name of a few letters and digits, e.g. shop" }));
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
            || times.iter().zip([(0, 59), (0, 23), (1, 31), (1, 12), (0, 7)]).any(|(field, (low, high))| !cron_field(field, low, high))
            || task.chars().any(|c| c.is_control() || c == '%')
        {
            return Err(say("A scheduled task is five time fields and a command, like: */15 * * * * php public/cron.php (digits, * / , - in the time fields; no % in the command)", &[]));
        }
        // cron drops a line whose command (with what goes before it here) passes 1000 characters, without a word.
        if command.len() > 900 {
            return Err(say("The command of a scheduled task can be 900 characters long at most", &[]));
        }
        let task = format!("{} {command}", times.join(" "));
        // For root only, before the command is in it: commands carry tokens and passwords, and
        // /etc/cron.d is readable by every account.
        // A new file each time, never readable by others even while empty: an account that
        // opened the file in such a moment would read the command through it later.
        sys.run("install", &["-m", "600", "/dev/null", &file], "")?;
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

/// Tries again for one running site (`name` is its file in the nginx directory) if it has no
/// certificate yet: its domain may point here by now. One site per call, so the caller can let
/// clients' actions in between and one site's failure does not keep the rest waiting.
pub fn retry_certificate(sys: &mut impl System, cfg: &Config, name: &str) -> Result<()> {
    let id = name.strip_prefix("webnoobs-wn").and_then(|n| n.strip_suffix(".conf")).and_then(|n| n.parse().ok());
    let (Some(id), Some(conf)) = (id, sys.read(&format!("{}/{name}", cfg.nginx_dir))) else { return Ok(()) };
    let (acct, Some(domain)) = (Account::new(cfg, id)?, served_domain(&conf)) else { return Ok(()) };
    if !sys.check("id", &["-u", &acct.user])? {
        return Ok(());
    }
    if conf.contains("listen 443") && !conf.contains(ACME_ROOT) {
        // A certificate from before the checks moved to ACME_ROOT: certbot remembers the folder
        // per certificate and would renew into the account's, which nginx no longer asks. Point
        // both at the new folder, or the certificate runs out within 90 days.
        sys.run("sh", &["-c", MAKE_ACME_ROOT, "sh", ACME_ROOT], "")?;
        acct.publish_site(sys, domain, conf.contains("return 503"))?;
        let renewal = format!("{}/../renewal/{domain}.conf", cfg.cert_dir);
        // No renewal file (a certificate of the operator's own making) is fine.
        sys.run("sh", &["-c", "sed -i \"$1\" \"$2\" || true", "sh", &format!("s#{}/public#{ACME_ROOT}#", acct.home), &renewal], "")?;
        return Ok(());
    }
    if conf.contains("listen 443") || conf.contains("return 503") {
        return Ok(());
    }
    let aliases = acct.aliases(sys, domain);
    if acct.certificate(sys, domain, &aliases, false)? {
        acct.publish_site(sys, domain, false)?;
    }
    Ok(())
}

/// Rewrites every site whose configuration is not what this version writes (after an update of
/// the agent), suspended ones as suspended. Run at start.
pub fn refresh_sites(sys: &mut impl System, cfg: &Config) -> Result<()> {
    // Written once; the operator may change the number, so a file that is there stays.
    if sys.read(PROCESS_LIMIT.0).is_none_or(|old| old == PROCESS_LIMIT_BEFORE) {
        sys.write(PROCESS_LIMIT.0, PROCESS_LIMIT.1)?;
    }
    // `publish` removes a vhost nginx rejects; with nginx broken beforehand that would be every site.
    sys.run("nginx", &["-t"], "").context("nginx rejects its configuration as it is; no site was rewritten")?;
    if !cfg.certbot_email.is_empty() {
        // The sites rewritten below point their certificate checks here; on a server set up
        // before that folder existed nothing else would create it, and every renewal would fail.
        sys.run("sh", &["-c", MAKE_ACME_ROOT, "sh", ACME_ROOT], "")?;
    }
    for name in sys.list(&cfg.nginx_dir) {
        let id = name.strip_prefix("webnoobs-wn").and_then(|n| n.strip_suffix(".conf")).and_then(|n| n.parse().ok());
        let (Some(id), Some(conf)) = (id, sys.read(&format!("{}/{name}", cfg.nginx_dir))) else { continue };
        let (acct, Some(domain)) = (Account::new(cfg, id)?, served_domain(&conf)) else { continue };
        // A vhost left from an account removed by hand: a pool written for a user that is gone
        // stops PHP for every site.
        if !sys.check("id", &["-u", &acct.user])? {
            eprintln!("{name} is left from an account that is gone; remove it");
            continue;
        }
        let suspended = conf.contains("return 503");
        // The PHP pool is part of a running site: an update that changes only the pool must reach it too.
        let pool_current = suspended || !acct.php() || sys.read(&acct.pool).as_deref() == Some(acct.pool_conf().as_str());
        if acct.site(sys, domain, suspended) == conf && pool_current {
            continue;
        }
        if let Err(e) = acct.publish_site(sys, domain, suspended) {
            // The site keeps running on what it had.
            sys.write(&acct.vhost, &conf)?;
            eprintln!("site {domain} keeps its old configuration: {e:#}");
        } else if conf.contains("listen 443") && !conf.contains(ACME_ROOT) {
            // The site checked in the account's folder until now: certbot's renewal file has to follow (see `retry_certificate`).
            let renewal = format!("{}/../renewal/{domain}.conf", cfg.cert_dir);
            sys.run("sh", &["-c", "sed -i \"$1\" \"$2\" || true", "sh", &format!("s#{}/public#{ACME_ROOT}#", acct.home), &renewal], "")?;
        }
    }
    Ok(())
}

/// The nginx site that already serves this domain, if any: another account's, or one of the
/// server's own (the billing panel, webmail). A client who could order such a name would get a
/// site under the operator's certificate, and their account's end would delete that certificate.
fn domain_owner(sys: &mut impl System, acct: &Account, domain: &str) -> Option<String> {
    // Taken means: someone serves the name itself or its www twin.
    let (www, bare) = (format!("www.{domain}"), domain.strip_prefix("www.").unwrap_or(domain));
    // The server's own name is taken by the server: as a client's domain it would share, rewrite
    // and on termination delete the certificate the server's own services use.
    let host = acct.cfg.public_host.to_ascii_lowercase();
    if [domain, www.as_str(), bare].contains(&host.as_str()) {
        return Some(host);
    }
    let own = acct.vhost.rsplit('/').next().unwrap_or_default().to_owned();
    // Not hidden files: nginx does not read them, and one left from a write that was cut off
    // would keep its names taken for good.
    sys.list(&acct.cfg.nginx_dir).into_iter().filter(|name| *name != own && !name.starts_with('.')).find(|name| {
        let conf = sys.read(&format!("{}/{name}", acct.cfg.nginx_dir)).unwrap_or_default();
        // Every server block of the file: the operator's files are not written by us.
        // shortcut: reads the files in NGINX_DIR only, not conf.d or includes; list those too when an operator keeps sites there.
        let conf = conf.replace(';', " ; ");
        let mut words = conf.split_whitespace();
        while words.by_ref().any(|word| word == "server_name") {
            if words.by_ref().take_while(|word| *word != ";").any(|name| [domain, &www, bare].iter().any(|wanted| name_covers(name, wanted))) {
                return true;
            }
        }
        false
    })
}

/// Whether a name from an nginx `server_name` line serves `domain`: the name itself, or one of
/// nginx's wildcard forms (`*.example.com`, `.example.com`, `www.example.*`).
// shortcut: a regular expression name (`~^www\d+\.example\.com$`) is not evaluated; add a regex crate when an operator uses one for names clients could order.
fn name_covers(name: &str, domain: &str) -> bool {
    let name = name.trim_matches(|c| c == '"' || c == '\'').to_ascii_lowercase();
    if let Some(parent) = name.strip_prefix("*.") {
        domain.ends_with(&format!(".{parent}"))
    } else if let Some(parent) = name.strip_prefix('.') {
        domain == parent || domain.ends_with(&name)
    } else if let Some(start) = name.strip_suffix(".*") {
        domain.starts_with(&format!("{start}."))
    } else {
        name == domain
    }
}

thread_local! {
    /// Language of whoever reads this request's error message; `apply` sets it.
    static LANGUAGE: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// The messages a client may get to read, in German; worded without "Sie" or "du" so they fit
/// formal and informal German alike. Everything else stays English, for the admin.
const GERMAN: &[(&str, &str)] = &[
    ("The command of a scheduled task can be 900 characters long at most", "Der Befehl einer geplanten Aufgabe darf höchstens 900 Zeichen lang sein"),
    ("That is not a public SSH key. It is one line like: ssh-ed25519 AAAA... name", "Das ist kein öffentlicher SSH-Schlüssel. Er ist eine Zeile wie: ssh-ed25519 AAAA... name"),
    ("A database name is 1 to 16 lowercase letters and digits, e.g. shop", "Ein Datenbankname besteht aus 1 bis 16 Kleinbuchstaben und Ziffern, z. B. shop"),
    ("This account has the database {} already", "Dieses Konto hat die Datenbank {} bereits"),
    ("{} is not an additional database of this account", "{} ist keine zusätzliche Datenbank dieses Kontos"),
    ("An account has at most 10 additional databases", "Ein Konto hat höchstens 10 zusätzliche Datenbanken"),
    ("This hosting account does not exist on the server (any more).", "Dieses Hosting-Konto gibt es auf dem Server nicht (mehr)."),
    ("The account {} exists on this server already, for {}. Nothing was changed.", "Das Konto {} gibt es auf diesem Server bereits, für {}. Es wurde nichts geändert."),
    ("This account is suspended.", "Dieses Konto ist gesperrt."),
    ("Your account has a file named database.sql (or database-….sql). Backups use that name and would replace it; please rename or move the file first.", "Im Konto liegt eine Datei namens database.sql (oder database-….sql). Backups nutzen diesen Namen und würden sie ersetzen; bitte die Datei vorher umbenennen oder verschieben."),
    ("\"{}\" is not a valid domain (expected e.g. example.org)", "„{}“ ist keine gültige Domain (erwartet wird z. B. example.org)"),
    ("The domain {} is already in use on this server", "Die Domain {} wird auf diesem Server bereits verwendet"),
    ("{} already belongs to this account", "{} gehört bereits zu diesem Konto"),
    ("{} is not an additional domain of this account", "{} ist keine zusätzliche Domain dieses Kontos"),
    (
        "Let's Encrypt could not verify {}. Point the domain at this server first, then add it again. The account's own domain {} has to point here as well.",
        "Let's Encrypt konnte {} nicht prüfen. Die Domain muss zuerst auf diesen Server zeigen; danach bitte erneut hinzufügen. Auch die eigene Domain des Kontos ({}) muss hierher zeigen.",
    ),
    (
        "Let's Encrypt could not verify {} together with this account's other domains ({}). All of them must point at this server: fix or remove the one that does not, then add it again.",
        "Let's Encrypt konnte {} zusammen mit den weiteren Domains dieses Kontos ({}) nicht prüfen. Alle müssen auf diesen Server zeigen: Die betroffene Domain bitte korrigieren oder entfernen; danach erneut hinzufügen.",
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
    (
        "Mail for {} needs proof that the domain is yours. Set the DNS TXT record {} to {} and try again once it is visible; that can take a while.",
        "Mail für {} braucht den Nachweis, dass die Domain dem Konto gehört. Dazu den DNS-TXT-Eintrag {} auf {} setzen und es erneut versuchen, sobald er sichtbar ist; das kann eine Weile dauern.",
    ),
];

/// A public SSH key as pasted, tidied to "type key name": one line, a key type sshd knows, a
/// base64 body, and a name of plain characters. No options in front: those could run commands.
fn ssh_key(typed: &str) -> Result<String> {
    let bad = || say("That is not a public SSH key. It is one line like: ssh-ed25519 AAAA... name", &[]);
    let mut words = typed.split_whitespace();
    let (kind, body) = (words.next().ok_or_else(bad)?, words.next().ok_or_else(bad)?);
    let name = words.collect::<Vec<_>>().join(" ");
    let known = ["ssh-ed25519", "ssh-rsa", "ecdsa-sha2-nistp256", "ecdsa-sha2-nistp384", "ecdsa-sha2-nistp521", "sk-ssh-ed25519@openssh.com", "sk-ecdsa-sha2-nistp256@openssh.com"];
    let base64 = (60..=1500).contains(&body.len()) && body.starts_with("AAAA") && body.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b));
    let plain = name.len() <= 100 && name.chars().all(|c| c.is_ascii_alphanumeric() || " @._-".contains(c));
    if typed.trim().contains(['\n', '\r']) || !known.contains(&kind) || !base64 || !plain {
        return Err(bad());
    }
    Ok(format!("{kind} {body} {name}").trim_end().to_owned())
}

/// The account's additional databases as the service's data lists them ("wn7_shop, wn7_blog").
/// Only names of this account's own shape count: the list comes back from the core.
fn more_databases(user: &str, data: &Value) -> Vec<String> {
    let own = |name: &&str| name.strip_prefix(user).and_then(|rest| rest.strip_prefix('_')).is_some_and(database_suffix);
    data["More databases"].as_str().unwrap_or("").split(", ").filter(own).map(str::to_owned).collect()
}

fn database_suffix(name: &str) -> bool {
    (1..=16).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Anyone can type any domain into an order. Before this server takes mail for one, its owner
/// has to show that it is theirs: a TXT record that names the account.
fn prove_domain(sys: &mut impl System, cfg: &Config, user: &str, domain: &str) -> Result<()> {
    if cfg.txt_lookup.is_empty() {
        return Ok(());
    }
    let (name, proof) = (format!("_webnoobs.{domain}"), format!("webnoobs-verify={user}"));
    // The closing quote keeps wn7's record from proving wn70's claim.
    let script = format!("{} \"$1\" | grep -qF -- \"$2\\\"\"", cfg.txt_lookup);
    if !sys.check("sh", &["-c", &script, "txt", &name, &proof])? {
        return Err(say(
            "Mail for {} needs proof that the domain is yours. Set the DNS TXT record {} to {} and try again once it is visible; that can take a while.",
            &[domain, &name, &proof],
        ));
    }
    Ok(())
}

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
    anyhow::Error::new(webnoobs_module::ForClient(message))
}

/// Whether cron takes this time field: numbers, ranges and steps within the field's bounds. A
/// field it rejects ("61", "5-1", "*/0") makes it skip the whole file without a word to anyone.
fn cron_field(field: &str, low: u32, high: u32) -> bool {
    // Digits only: Rust would read "+5" as a number, cron would not and drops the whole file.
    let number = |n: &str| n.parse::<u32>().ok().filter(|m| n.bytes().all(|b| b.is_ascii_digit()) && n.len() <= 2 && (low..=high).contains(m));
    field.split(',').all(|item| {
        let (range, step) = item.split_once('/').map_or((item, None), |(range, step)| (range, Some(step)));
        let range_ok = range == "*"
            || match range.split_once('-') {
                Some((from, to)) => matches!((number(from), number(to)), (Some(from), Some(to)) if from <= to),
                // cron takes a step only after a range or a star.
                None => step.is_none() && number(range).is_some(),
            };
        range_ok && step.is_none_or(|step| step.bytes().all(|b| b.is_ascii_digit()) && step.parse::<u32>().is_ok_and(|step| (1..=high).contains(&step)))
    })
}

/// nginx has to get into the folder Let's Encrypt's checks are served from, whatever umask the
/// agent was started with (by hand from a root shell with 077, say).
const MAKE_ACME_ROOT: &str = r#"umask 022; mkdir -p "$1""#;

/// How many programs one account may have running: without a limit a program that keeps starting
/// others takes every process the server has, and then nothing starts for anybody, the agent's
/// own steps included. All accounts are in the group; PAM applies the file to what is started
/// for them (SFTP logins, scheduled tasks, the agent's own helpers).
// shortcut: PHP's workers are started by PHP-FPM, not through PAM, so what PHP code starts is not
// under this limit (the unit's TasksMax is); give each account a systemd slice when that matters.
const PROCESS_LIMIT: (&str, &str) = ("/etc/security/limits.d/webnoobs.conf", "# Written by webnoobs-agent when missing; change the number as you like.\n@webnoobs hard nproc 1000\n");
/// What earlier versions wrote: too few, since every open IMAP connection of the account's
/// mailboxes is a program of the account too. Replaced where the operator has not changed it.
const PROCESS_LIMIT_BEFORE: &str = "# Written by webnoobs-agent when missing; change the number as you like.\n@webnoobs hard nproc 200\n";

/// Connections one account's database login may hold at a time. The server has 151 for
/// everybody by default; without a limit one site (or one script in a loop) takes them all.
// shortcut: one number for every plan; make it a product setting when a plan needs more.
const DB_CONNECTIONS: u32 = 25;
/// Ends everything an account runs, in one pass of the kernel ("all I may signal"), which also
/// gets a program that keeps starting its successor. Only the effective user is the account's:
/// with the real one too (setpriv, runuser) the helper would be the account's to signal, and a
/// program that stops everything it can in a loop stopped the helper before its kill. The real
/// user is one nothing runs as. perl because it changes users without starting a program anew
/// (that would make the account the saved user, which counts for signals as well). If the users
/// are not exactly as asked it does nothing: as root, that kill would end the whole server.
const END_ALL: &str = r#"$< = $ARGV[1]; $> = $ARGV[0]; die "uid\n" unless $< == $ARGV[1] && $> == $ARGV[0] && $> > 0; kill "KILL", -1"#;
/// The shell line around it: $1 the account, $2 END_ALL. Its environment is empty (the agent's
/// own holds the database admin command). Ten seconds at most, then root's sweep follows.
const END_ALL_SH: &str = "uid=$(id -u \"$1\") && env -i PATH=\"$PATH\" timeout -s KILL 10 perl -e \"$2\" \"$uid\" 1999999 2>/dev/null";
/// Root's part of ending an account's programs: until a pass finds none. The account can stop the
/// helper that runs as itself, and a program that keeps starting its successor can slip through
/// one pass; "done" must mean that nothing is left running. What has ended and only waits for its
/// parent to notice (a zombie) does not count: it runs nothing, and pkill would find it for ever.
/// Counted by the real user (-U): the mail server delivers to the account's mailboxes as root
/// with the account as effective user, and a steady stream of mail is not the account's program.
const SWEEP: &str = "for pass in 1 2 3 4 5; do pkill -KILL -u \"$1\"; pgrep -U \"$1\" -r R,S,D,T,t,I >/dev/null || exit 0; sleep 1; done; echo \"programs of $1 are still running\" >&2; exit 1";

/// Accounts get the user id UID_BASE + service number: above what useradd hands out by itself.
const UID_BASE: u64 = 2_000_000;

pub fn apply(sys: &mut impl System, cfg: &Config, action: Action, svc: &ServiceCtx) -> Result<Option<Value>> {
    LANGUAGE.with(|l| l.replace(svc.language.clone()));
    let acct = Account::new(cfg, svc.service_id)?;
    let user = acct.user.as_str();
    // Everything but creating and cleaning up needs the account to be there. Without this, a late
    // "add a domain" on a deleted account writes a PHP pool for a user that is gone, and PHP-FPM
    // stops for every site at its next reload.
    if !matches!(action, Action::Create | Action::Terminate | Action::Renew) && !sys.check("id", &["-u", user])? {
        return Err(say("This hosting account does not exist on the server (any more).", &[]));
    }
    // Billing offers clients no actions on a suspended service, but a request that was on its way
    // when the suspension came arrives after it. A mailbox, a scheduled task, an SSH key or a
    // rewritten site then would bring the account back to life. Measuring disk usage changes nothing.
    if matches!(action, Action::Custom) && svc.custom_action != "usage" && sys.read(&acct.vhost).is_some_and(|conf| conf.contains("return 503")) {
        return Err(say("This account is suspended.", &[]));
    }
    // Nor on one whose site is gone: a terminate that stopped half-way. Its domain may be
    // another account's by now, and a rewritten site would take it back.
    if matches!(action, Action::Custom) && svc.custom_action != "usage" && sys.read(&acct.vhost).is_none() {
        return Err(say("This hosting account does not exist on the server (any more).", &[]));
    }
    // The same for the actions that write the site anew.
    if matches!(action, Action::Suspend | Action::Unsuspend | Action::Renew)
        && sys.read(&acct.vhost).is_none()
        && let Ok(domain) = valid_domain(&svc.label)
        && let Some(other) = domain_owner(sys, &acct, &domain)
    {
        eprintln!("{domain} is served by {other}");
        return Err(say("The domain {} is already in use on this server", &[&domain]));
    }
    match action {
        Action::Create => {
            let domain = valid_domain(&svc.label)?;
            if let Some(other) = domain_owner(sys, &acct, &domain) {
                // Which account or site has it is for the team (stderr), not for the client who asks.
                eprintln!("{domain} is served by {other}");
                return Err(say("The domain {} is already in use on this server", &[&domain]));
            }
            // The account is there already, for another site: billing's numbers and the server's do
            // not match (a restored billing backup). Creating would hand the old site's files,
            // database, mail and SSH keys to a new client.
            if let Some(existing) = sys.read(&acct.vhost).and_then(|conf| served_domain(&conf).map(str::to_owned))
                && existing != domain
            {
                return Err(say("The account {} exists on this server already, for {}. Nothing was changed.", &[user, &existing]));
            }
            // A certificate for the name that no site of ours explains is the operator's (the mail
            // server's, say). A new account would serve its site under it, and delete it at its end.
            if sys.read(&acct.vhost).is_none() && sys.read(&acct.fullchain(&domain)).is_some() {
                eprintln!("{domain} has a certificate on this server that no site of ours explains");
                return Err(say("The domain {} is already in use on this server", &[&domain]));
            }
            sys.run("groupadd", &["--force", "webnoobs"], "")?;
            if !sys.check("id", &["-u", user])? {
                // A user id of its own, from the service number, which is never given twice. Left
                // to useradd, the next account would get the id of the one terminated last, and
                // with it whatever that one left outside its home (a setuid file in /var/tmp, say).
                let uid = (UID_BASE + user[2..].parse::<u64>().context("the account name has no number")?).to_string();
                // No shell: access is SFTP only (see README for the sshd Match block).
                // The group the same: useradd alone would number it after the highest there is,
                // which is the number of the account terminated last whenever that was the newest.
                sys.run("groupadd", &["--force", "--gid", &uid, user], "")?;
                #[rustfmt::skip]
                sys.run("useradd", &["--uid", &uid, "--gid", user, "--no-log-init", "--create-home", "--home-dir", &acct.home, "--shell", "/usr/sbin/nologin", "--groups", "webnoobs", user], "")?;
            }
            // useradd enters the user before it makes the home: where that failed (disk full), a
            // retry finds the user and would never get a home.
            sys.run("sh", &["-c", "[ -d \"$2\" ] || install -d -m 750 -o \"$1\" -g \"$1\" \"$2\"", "sh", user, &acct.home], "")?;
            let disk = set_quota(sys, cfg, user, svc)?;
            // Always a fresh password, so a retried create still ends with one the client was told.
            let password = password()?;
            sys.run("chpasswd", &[], &format!("{user}:{password}\n")).context("setting the password")?;
            let public = format!("{}/public", acct.home);
            // As the account itself: on a repeated create the home directory is the client's
            // already, and root must not create or write where a link of theirs may point.
            let first_page = "umask 022; mkdir -p \"$1\" && cd \"$1\" && { [ -e index.html ] || [ -e index.php ] || cat > index.html; }";
            let page = format!("<!doctype html><meta charset=\"utf-8\"><title>{domain}</title><h1>{domain}</h1><p>A new website is coming soon.</p>\n");
            sys.run("runuser", &["-u", user, "--", "sh", "-c", first_page, "sh", &public], &page)?;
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
                     ALTER USER '{user}'@'localhost' IDENTIFIED BY '{db_password}' WITH MAX_USER_CONNECTIONS {DB_CONNECTIONS} ACCOUNT UNLOCK;\n\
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
            // The lock keeps new logins out; a session that is open already (held by a script of
            // another account, say) would go on reading and writing. None open is fine.
            let _ = acct.sql(sys, &format!("KILL USER '{user}'@'localhost';\n"));
            mail::suspend(sys, cfg, user, true)?;
            // Last, when nothing can start new ones: what the account left running (a mailer, a
            // miner, open SFTP and mail sessions) ends with the suspension. None running is fine.
            // First END_ALL, then root's sweep. No pkill before it: at terminate that order ended
            // in "Cannot fork" for the agent in the container test.
            sys.run("sh", &["-c", &format!("{END_ALL_SH}; {SWEEP}"), "sh", user, END_ALL], "")?;
            Ok(None)
        }
        // A renewal is sent for a service billing takes for running. If a suspension got half-way
        // and then failed (or its answer came too late), billing never heard of it and nothing
        // else would undo it: so a paid term switches everything on, as unsuspending does.
        Action::Renew if !sys.check("id", &["-u", user])? => Ok(None),
        Action::Unsuspend | Action::Renew => {
            let domain = valid_domain(&svc.label)?;
            sys.run("usermod", &["--unlock", "--expiredate", "", user], "")?;
            // The task the client had set is in the service's data.
            // One that is refused (saved before the time fields were checked) must not keep a paid
            // site locked: it stays off, and the client sets it anew.
            // Only the refusal: a file that could not be written is a failure like any other.
            // Billing then hears that the task is gone, so the service page does not go on showing it.
            let mut without_task = None;
            if let Some(task) = svc.data["Scheduled task"].as_str()
                && let Err(e) = acct.schedule(sys, Some(task))
            {
                if e.downcast_ref::<webnoobs_module::ForClient>().is_none() {
                    return Err(e);
                }
                eprintln!("{user}: the scheduled task was not set again: {e:#}");
                let mut data = svc.data.clone();
                data.as_object_mut().map(|d| d.remove("Scheduled task"));
                without_task = Some(data);
            }
            acct.publish_site(sys, &domain, false)?;
            // The limit again: accounts from before it existed get it here.
            acct.sql(sys, &format!("ALTER USER IF EXISTS '{user}'@'localhost' WITH MAX_USER_CONNECTIONS {DB_CONNECTIONS} ACCOUNT UNLOCK;\n"))?;
            mail::suspend(sys, cfg, user, false)?;
            Ok(without_task)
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
        Action::Custom if svc.custom_action == "backup" => {
            dump_name_free(sys, user, &acct.home)?;
            let made = (|| -> Result<()> {
                if !cfg.mysql.is_empty() {
                    // Root makes the dump, the account's own user writes it into the home directory:
                    // whatever the client has put at that path, only their own rights apply.
                    // That writer starts inside root's shell, so it is given an empty environment here:
                    // the agent's own (the database admin command among it) is not for the account.
                    // The main database goes to database.sql, an additional one (wn7_shop) to database-shop.sql.
                    let script = format!(
                        "set -e; umask 077; user=$1; home=$2; mkdir -p /var/lib/webnoobs-agent/dumps; tmp=/var/lib/webnoobs-agent/dumps/$user; shift 2; \
                         for db in \"$user\" \"$@\"; do {} \"$db\" > \"$tmp\"; \
                         file=database.sql; [ \"$db\" = \"$user\" ] || file=\"database-${{db#\"$user\"_}}.sql\"; \
                         env -i PATH=\"$PATH\" runuser -u \"$user\" -- sh -c 'umask 077; cat > \"$1/$2\"' sh \"$home\" \"$file\" < \"$tmp\"; done",
                        cfg.mysqldump
                    );
                    let more = more_databases(user, &svc.data);
                    let mut args = vec!["-c", script.as_str(), "sh", user, acct.home.as_str()];
                    args.extend(more.iter().map(String::as_str));
                    // On disk, not in /tmp or /run: those are memory, and a large database would fill them.
                    // In a folder of its own: made here with umask 077, it must not be the parent of
                    // the certificate checks (nginx reads those) or the billing core's data folder.
                    // The dump lies at a path only root can write to, and is removed here whatever
                    // happened: a step stopped at its deadline is killed and cleans up nothing itself.
                    let dumped = sys.run("sh", &args, "").context("dumping the databases");
                    sys.remove(&format!("/var/lib/webnoobs-agent/dumps/{user}"))?;
                    dumped?;
                }
                // shortcut: runs while the request waits, so a site of many gigabytes outlasts the core's
                // two-minute timeout (the backup still finishes); make it a background job when sites grow.
                sys.run("runuser", &["-u", user, "--", "sh", "-c", BACKUP, "sh", &acct.home], "").context("writing the backup")?;
                Ok(())
            })();
            if made.is_err() {
                // Whatever stopped it (a full account, a database that is gone, the deadline, which
                // gives the script no chance to tidy up): no dump and no half archive stay behind.
                // They would fill the account, and a dump left lying refuses every later backup.
                let _ = sys.run("runuser", &["-u", user, "--", "sh", "-c", TIDY, "sh", &acct.home], "");
            }
            made?;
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
            dump_name_free(sys, user, &acct.home)?;
            // Unpacked by the account's own user, over what is there: files made since stay.
            // Not the SSH keys: who may log in is decided now, not by an archive from before a key was taken away.
            let unpack = "set -e; umask 022; cd \"$1\"; rm -f database.sql database-*.sql; tar -xzf \"backups/$2\" --exclude=./.ssh";
            let restored = (|| -> Result<()> {
            sys.run("runuser", &["-u", user, "--", "sh", "-c", unpack, "sh", &acct.home, name], "").context("unpacking the backup")?;
            // The dump comes from the client's own files, so it must not run with more rights than
            // the client's database user has. The password travels on stdin, not in the process list.
            if let (Some(client), Some(db_password)) = (cfg.mysql.split_whitespace().next(), svc.data["Database password"].as_str()) {
                // set -e: a refused import must not end in the "rm" and count as restored.
                // database-shop.sql goes into wn7_shop; the client's rights end at their own databases.
                // An additional database the client has removed since ($3 lists those there are)
                // is skipped: the rest of the backup is still theirs to get back, and the restore
                // must not stop half-way. Asking the server instead would also skip, and report
                // success, when it is only busy.
                let import = format!(
                    "read -r MYSQL_PWD; export MYSQL_PWD; set -e; cd \"$1\"; trap 'rm -f database.sql database-*.sql' EXIT; for file in database.sql database-*.sql; do [ -f \"$file\" ] || continue; \
                     db=$2; [ \"$file\" = database.sql ] || {{ name=${{file#database-}}; db=\"$2_${{name%.sql}}\"; }}; \
                     [ \"$file\" = database.sql ] || case \" $3 \" in *\" $db \"*) ;; *) rm -f \"$file\"; continue;; esac; \
                     {client} -u \"$2\" \"$db\" < \"$file\"; rm -f \"$file\"; done"
                );
                let there = more_databases(user, &svc.data).join(" ");
                sys.run("runuser", &["-u", user, "--", "sh", "-c", &import, "sh", &acct.home, user, &there], &format!("{db_password}\n")).context("restoring the database")?;
            }
            Ok(())
            })();
            if restored.is_err() {
                // A full account, a refused import, the deadline: the unpacked dump must not stay.
                // It would refuse every later backup and restore, for a file the client never made.
                let _ = sys.run("runuser", &["-u", user, "--", "sh", "-c", TIDY, "sh", &acct.home], "");
            }
            restored?;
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
        Action::Custom if matches!(svc.custom_action.as_str(), "set-ssh-key" | "remove-ssh-key") => {
            let key = if svc.custom_action == "set-ssh-key" { Some(ssh_key(&svc.custom_input)?) } else { None };
            // Written with the account's own rights: its home is its own, and a link planted
            // there must not make root write elsewhere. `restrict`: file transfer, nothing else.
            let line = key.as_ref().map_or(String::new(), |key| format!("restrict {key}\n"));
            const WRITE: &str = "umask 077; mkdir -p \"$1/.ssh\" && cat > \"$1/.ssh/authorized_keys\"";
            sys.run("runuser", &["-u", user, "--", "sh", "-c", WRITE, "sh", &acct.home], &line).context("writing the SSH key")?;
            let mut data = if svc.data.is_object() { svc.data.clone() } else { json!({}) };
            match key {
                Some(key) => data["SSH key"] = json!(key),
                None => drop(data.as_object_mut().and_then(|d| d.remove("SSH key"))),
            }
            Ok(Some(data))
        }
        Action::Custom if matches!(svc.custom_action.as_str(), "add-database" | "remove-database") => {
            if cfg.mysql.is_empty() {
                bail!("this server has no databases");
            }
            let name = svc.custom_input.trim();
            if !database_suffix(name) {
                return Err(say("A database name is 1 to 16 lowercase letters and digits, e.g. shop", &[]));
            }
            let full = format!("{user}_{name}");
            let mut list = more_databases(user, &svc.data);
            if svc.custom_action == "add-database" {
                if list.contains(&full) {
                    return Err(say("This account has the database {} already", &[&full]));
                }
                if list.len() >= 10 {
                    return Err(say("An account has at most 10 additional databases", &[]));
                }
                // In a GRANT an underscore stands for any character, so it is written escaped.
                acct.sql(sys, &format!("CREATE DATABASE IF NOT EXISTS `{full}`;\nGRANT ALL PRIVILEGES ON `{user}\\_{name}`.* TO '{user}'@'localhost';\n"))?;
                list.push(full);
            } else {
                if !list.contains(&full) {
                    return Err(say("{} is not an additional database of this account", &[&full]));
                }
                // A session the client left open on it must not hold the agent for the whole step.
                acct.sql(sys, &format!("SET SESSION lock_wait_timeout = 10;\nSET SESSION foreign_key_checks = 0;\nDROP DATABASE IF EXISTS `{full}`;\n"))?;
                // Fails when the right is gone already, which is the case when a removal is
                // repeated because its answer got lost; a right to a database that is gone harms nobody.
                let _ = acct.sql(sys, &format!("REVOKE ALL PRIVILEGES ON `{user}\\_{name}`.* FROM '{user}'@'localhost';\n"));
                list.retain(|db| *db != full);
            }
            let mut data = if svc.data.is_object() { svc.data.clone() } else { json!({}) };
            if list.is_empty() {
                drop(data.as_object_mut().and_then(|d| d.remove("More databases")));
            } else {
                data["More databases"] = json!(list.join(", "));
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
            if matches!(svc.custom_action.as_str(), "add-mailbox" | "add-forward") {
                prove_domain(sys, cfg, user, address.rsplit('@').next().unwrap_or_default())?;
            }
            let mut data = if svc.data.is_object() { svc.data.clone() } else { json!({}) };
            data["_actions"] = offered_actions(cfg);
            if svc.custom_action == "remove-mailbox" {
                mail::remove(sys, cfg, user, &address, data.get(&address).is_some())?;
                data.as_object_mut().map(|d| d.remove(&address));
            } else if svc.custom_action == "add-forward" {
                let Some(target) = mail::valid_target(target).filter(|target| *target != address) else {
                    return Err(say("\"{}\" is no address mail can be forwarded to (expected e.g. kim@example.com, and not the address itself)", &[target.trim()]));
                };
                mail::forward(sys, cfg, user, &address, &target, mail::most(&svc.config))?;
                data[&address] = json!(format!("→ {target}"));
            } else {
                // The service page lists each mailbox with its password, like the other logins.
                let password = password()?;
                mail::set(sys, cfg, user, &address, &password, svc.custom_action == "add-mailbox", mail::most(&svc.config))?;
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
                        eprintln!("{alias} is served by {other}");
                        return Err(say("The domain {} is already in use on this server", &[&alias]));
                    }
                    // As at Create: a certificate of its own is the operator's (the mail server's,
                    // say), and the account would get the name into its own and serve a site under it.
                    if sys.read(&acct.fullchain(&alias)).is_some() {
                        eprintln!("{alias} has a certificate on this server that no site of ours explains");
                        return Err(say("The domain {} is already in use on this server", &[&alias]));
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
                if !before.is_empty() {
                    // One certificate covers all the account's names, so an older one that has
                    // moved away fails it just the same: do not blame the new name alone.
                    return Err(say("Let's Encrypt could not verify {} together with this account's other domains ({}). All of them must point at this server: fix or remove the one that does not, then add it again.", &[&alias, &before.join(", ")]));
                }
                return Err(say("Let's Encrypt could not verify {}. Point the domain at this server first, then add it again. The account's own domain {} has to point here as well.", &[&alias, &domain]));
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
            // As on create: if the account on this server is another site's than billing says
            // (its numbers come from a restored backup), deleting it would destroy a stranger's
            // site, mail and databases. Without a domain in the request nothing can be compared.
            if let (Some(existing), Ok(wanted)) = (&served, valid_domain(&svc.label))
                && *existing != wanted
            {
                bail!("the account {user} on this server serves {existing}, not {wanted}; nothing was deleted");
            }
            // A terminate that failed half-way has removed the vhost already. Its repeat takes the
            // domain from the request then, unless another account serves it by now.
            // Only while something of the account is still there: for an order that was never set
            // up, the name in the request is just what a client typed, and the certificate under
            // that name (the mail server's, say) is not theirs.
            let left = sys.check("id", &["-u", user])?;
            let served = served.or_else(|| valid_domain(&svc.label).ok().filter(|domain| left && domain_owner(sys, &acct, domain).is_none()));
            acct.schedule(sys, None)?;
            acct.publish(sys, None, false)?;
            if let Some(domain) = served.filter(|_| !cfg.certbot_email.is_empty()) {
                // A delete that failed (certbot was busy renewing, say) must not pass for done: the
                // certificate left behind would keep the domain from ever being ordered again.
                if !sys.check("certbot", &["delete", "--non-interactive", "--cert-name", &domain])? && sys.read(&format!("{}/../renewal/{domain}.conf", cfg.cert_dir)).is_some() {
                    bail!("the certificate of {domain} could not be deleted; the account is still there, terminate again");
                }
            }
            if sys.check("id", &["-u", user])? {
                // As the account itself, signal "everything I may signal": one pass of the kernel.
                // The mail logins first, as at suspend: they are Dovecot's own, locking the Unix
                // user does not end them, and each one starts a program as the account.
                mail::suspend(sys, cfg, user, true)?;
                // A process that keeps starting its successor slips through pkill's list, and
                // userdel refuses while anything of the account is left running.
                // That helper runs as the account, so the account can stop it (kill -STOP -1 in a
                // loop): it gets ten seconds, then root's pkill follows. Its environment is empty
                // (the agent's own is not for a process of the account).
                // No pkill before it: with one, the container test's chain of programs ended in
                // "Cannot fork" for the agent itself, three runs out of three.
                // No login from here on: one that arrives between the kill and userdel would make
                // userdel refuse, with the site and the mail gone already.
                sys.run("usermod", &["--lock", "--expiredate", "1", user], "")?;
                sys.check("sh", &["-c", END_ALL_SH, "sh", user, END_ALL])?;
                sys.run("sh", &["-c", SWEEP, "sh", user], "")?;
                sys.run("userdel", &["--remove", user], "")?;
            }
            // The mail tables after the account's programs have ended, not before: publishing
            // takes seconds, and a program that keeps starting its successor would use them.
            mail::forget(sys, cfg, user)?;
            // userdel leaves both: the account's group, because the web server is a member of it,
            // and a crontab the account made for itself (PHP can call crontab). Gone already is fine.
            sys.check("groupdel", &[user])?;
            sys.remove(&format!("/var/spool/cron/crontabs/{user}"))?;
            // A dump of a backup that an agent restart cut short.
            sys.remove(&format!("/var/lib/webnoobs-agent/dumps/{user}"))?;
            // What a half-finished create or an interrupted userdel left of the home directory.
            // rm does not follow links; the path is ours (web root + account name).
            sys.run("rm", &["-rf", "--one-file-system", "--", &acct.home], "")?;
            let more: String = more_databases(user, &svc.data).iter().map(|db| format!("DROP DATABASE IF EXISTS `{db}`;\n")).collect();
            // An open session with a transaction would make the drop wait for its lock, for as
            // long as this step may take: end the sessions, and wait a minute at most.
            // Locked first: a script that logs in again right after the kill would hold the drop up anew.
            let _ = acct.sql(sys, &format!("ALTER USER IF EXISTS '{user}'@'localhost' ACCOUNT LOCK;\nKILL USER '{user}'@'localhost';\n"));
            // Additional databases billing never heard of (the answer to "add database" was lost
            // on its way) go too: the server is asked for every database named after the account,
            // and what it answers is run as the statements that drop them.
            if !cfg.mysql.is_empty() {
                let unlisted = format!(
                    "SELECT 'SET SESSION lock_wait_timeout = 60;' UNION ALL SELECT 'SET SESSION foreign_key_checks = 0;' UNION ALL \
                     SELECT CONCAT('DROP DATABASE IF EXISTS `', schema_name, '`;') FROM information_schema.schemata WHERE schema_name REGEXP '^{user}_[a-z0-9]{{1,16}}$';\n"
                );
                sys.run("sh", &["-c", &format!("sql=$({0} -N) && printf '%s\\n' \"$sql\" | {0}", cfg.mysql)], &unlisted).context("database")?;
            }
            // Without the checks: a table of one database that points at a table of another (the
            // account's own two, linked by a foreign key) would refuse the first DROP for ever.
            acct.sql(sys, &format!("SET SESSION lock_wait_timeout = 60;\nSET SESSION foreign_key_checks = 0;\n{more}DROP DATABASE IF EXISTS `{user}`;\nDROP USER IF EXISTS '{user}'@'localhost';\n"))?;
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
            txt_lookup: "dig +short TXT".into(),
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
            "$host.de", "*.a.de", &format!("{}.de", "a".repeat(64)), "192.168.0.1",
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
                "groupadd --force --gid 2000007 wn7",
                "useradd --uid 2000007 --gid wn7 --no-log-init --create-home --home-dir /var/www/wn7 --shell /usr/sbin/nologin --groups webnoobs wn7",
                "sh -c [ -d \"$2\" ] || install -d -m 750 -o \"$1\" -g \"$1\" \"$2\" sh wn7 /var/www/wn7",
                "chpasswd ",
                "runuser -u wn7 -- sh -c umask 022; mkdir -p \"$1\" && cd \"$1\" && { [ -e index.html ] || [ -e index.php ] || cat > index.html; } sh /var/www/wn7/public",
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
        assert_eq!(vhost.matches("server {").count(), vhost.matches("    disable_symlinks if_not_owner from=/var/www/wn7;\n").count());
        assert!(vhost.contains("fastcgi_pass unix:/run/php/webnoobs-wn7.sock;"));
        assert!(vhost.contains("client_max_body_size 64m;") && vhost.contains("upload_max_filesize=64M\npost_max_size=64M\";"));
        assert!(vhost.contains("location / { try_files $uri $uri/ /index.php?$args; }"));
        assert!(vhost.contains("location ~ /\\.(?!well-known/) { return 404; }\n    location / {"));
        let pool = &sys.files[POOL];
        assert!(pool.contains("user = wn7") && pool.contains("open_basedir] = /var/www/wn7\n") && pool.contains("sys_temp_dir] = /var/www/wn7/tmp"));
        assert!(pool.contains("php_admin_value[error_log] = /var/www/wn7/php-error.log\n"));
        assert!(sys.log.iter().any(|l| l.starts_with("runuser -u wn7 -- sh -c umask 022; mkdir -p") && l.ends_with("/var/www/wn7/public")), "the first page is written as the account");

        // Repeating create is harmless: no second useradd.
        sys.log.clear();
        apply(&mut sys, &cfg, Action::Create, &svc(7, "example.org")).unwrap();
        assert!(!sys.log.iter().any(|l| l.starts_with("useradd")));

        // The same domain can't be given to a second account.
        // The server's own sites are taken too, whichever block of the file names them.
        sys.files.insert("/etc/nginx/sites-enabled/panel".into(), "server { server_name _; }\nserver {\n  listen 443 ssl;\n  server_name Billing.Example.com\n    mail.example.com;\n}\n".into());
        // Also written with a tab, in quotes, or as one of nginx's wildcards.
        sys.files.insert("/etc/nginx/sites-enabled/more".into(), "server {\n  server_name\tpanel.example.net \"quoted.example.net\";\n}\nserver { server_name *.wild.example.net .both.example.net shop.*; }\n".into());
        for taken in ["billing.example.com", "www.mail.example.com", "panel.example.net", "quoted.example.net", "login.wild.example.net", "both.example.net", "a.both.example.net", "shop.de"] {
            assert!(apply(&mut sys, &cfg, Action::Create, &svc(8, taken)).unwrap_err().to_string().contains("already in use"), "{taken}");
        }
        // The same number for another site is not a retry: the old site is not handed over.
        let taken = apply(&mut sys, &cfg, Action::Create, &svc(7, "newcomer.org")).unwrap_err().to_string();
        assert!(taken.contains("wn7 exists on this server already, for example.org"), "{taken}");
        // The same mismatch must not delete that account either.
        let kept = apply(&mut sys, &cfg, Action::Terminate, &svc(7, "other.org")).unwrap_err().to_string();
        assert!(kept.contains("serves example.org, not other.org") && sys.files.contains_key(VHOST), "{kept}");
        assert!(sys.files[VHOST].contains("server_name example.org"));
        let err = apply(&mut sys, &cfg, Action::Create, &svc(8, "example.org")).unwrap_err();
        assert!(err.to_string().contains("already in use"), "{err}");
        assert!(!sys.users.contains("wn8"));
        // Nor the server's own name, with or without www.
        for own in ["web1.example.net", "www.web1.example.net", "WEB1.example.net"] {
            let err = apply(&mut sys, &cfg, Action::Create, &svc(8, own)).unwrap_err();
            assert!(err.to_string().contains("already in use"), "{err}");
        }
        assert!(!sys.users.contains("wn8"));

        apply(&mut sys, &cfg, Action::Suspend, &svc(7, "example.org")).unwrap();
        assert!(sys.files[VHOST].contains("return 503") && !sys.files[VHOST].contains("root "));
        assert!(sys.log.last().unwrap().contains("pkill -KILL -u"), "what the account left running ends: {:?}", sys.log.last());
        // A client's action that arrives after the suspension does not bring the site back.
        let mut late = svc(7, "example.org");
        (late.custom_action, late.custom_input) = ("add-domain".into(), "late.example.com".into());
        let refused = apply(&mut sys, &cfg, Action::Custom, &late).unwrap_err();
        for action in ["backup", "set-cron", "add-mailbox", "new-database-password"] {
            late.custom_action = action.into();
            let err = apply(&mut sys, &cfg, Action::Custom, &late).unwrap_err();
            assert!(err.to_string().contains("suspended"), "{action}: {err}");
        }
        let late = refused;
        assert!(late.to_string().contains("suspended") && sys.files[VHOST].contains("return 503"), "{late}");
        assert!(!sys.files.contains_key(POOL), "no PHP while suspended");
        assert!(sys.log.contains(&"usermod --lock --expiredate 1 wn7".to_string()));

        apply(&mut sys, &cfg, Action::Unsuspend, &svc(7, "example.org")).unwrap();
        assert!(sys.files[VHOST].contains("root /var/www/wn7/public;") && sys.files.contains_key(POOL));

        apply(&mut sys, &cfg, Action::Terminate, &svc(7, "")).unwrap();
        assert!(!sys.files.contains_key(VHOST) && !sys.files.contains_key(POOL));
        assert!(!sys.users.contains("wn7"));
        apply(&mut sys, &cfg, Action::Terminate, &svc(7, "")).unwrap(); // again: nothing left, no error
        // A click that arrives after the account is gone writes nothing (a pool for a missing user stops PHP-FPM).
        for action in [Action::Unsuspend, Action::Suspend, Action::Password, Action::Custom] {
            assert!(apply(&mut sys, &cfg, action, &svc(7, "example.org")).unwrap_err().to_string().contains("does not exist"));
        }
        assert!(sys.files.keys().all(|f| !f.ends_with(".conf")), "{:?}", sys.files.keys());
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

        // An SSH key: one tidy line, written with the account's own rights, limited to file transfer.
        let body = format!("AAAAC3NzaC1lZDI1NTE5AAAA{}", "x".repeat(44));
        let keyed = custom(&mut sys, 7, "example.org", "set-ssh-key", &format!("  ssh-ed25519   {body}  kim@laptop \n"), &data).unwrap().unwrap();
        assert_eq!(keyed["SSH key"], format!("ssh-ed25519 {body} kim@laptop"));
        assert_eq!(sys.log.last().unwrap(), "runuser -u wn7 -- sh -c umask 077; mkdir -p \"$1/.ssh\" && cat > \"$1/.ssh/authorized_keys\" sh /var/www/wn7");
        let before = sys.log.len();
        for bad in [
            String::new(),
            "ssh-ed25519".into(),
            format!("ssh-dss {body}"),
            format!("command=\"id\" ssh-ed25519 {body}"),
            format!("ssh-ed25519 {body} a\nssh-ed25519 {body} b"),
            format!("ssh-ed25519 {body} $(id)"),
            "ssh-ed25519 AAAA".into(),
            format!("ssh-ed25519 {body}!"),
        ] {
            assert!(custom(&mut sys, 7, "example.org", "set-ssh-key", &bad, &data).is_err(), "{bad}");
        }
        assert_eq!(sys.log.len(), before, "a refused key writes nothing");
        let removed = custom(&mut sys, 7, "example.org", "remove-ssh-key", "", &keyed).unwrap().unwrap();
        assert!(removed.get("SSH key").is_none() && removed["User"] == "wn7");

        let set = custom(&mut sys, 7, "example.org", "set-cron", " */15  * * * *   php public/cron.php --all ", &data).unwrap().unwrap();
        assert_eq!(set["Scheduled task"], "*/15 * * * * php public/cron.php --all");
        assert!(sys.files[CRON].ends_with("\n*/15 * * * * wn7 cd /var/www/wn7 && php public/cron.php --all\n"), "{}", sys.files[CRON]);
        // Nothing that is not a schedule plus a command on one line gets into root's cron file.
        for bad in ["", "* * * * *", "* * * * php x.php", "@reboot x x x x sh", "* * * * * date +%s", "* * * * * a\n* * * * * root id", "*/5 * * $(id) * x", "a b c d e f", "61 * * * * x", "* 24 * * * x", "* * 0 * * x", "* * * 13 * x", "* * * * 8 x", "5-1 * * * * x", "*/0 * * * * x", "- * * * * x", "1,,2 * * * * x", "/5 * * * * x", "5/5 * * * * x"] {
            assert!(custom(&mut sys, 7, "example.org", "set-cron", bad, &data).is_err(), "{bad}");
        }
        assert_eq!(sys.files[CRON].lines().count(), 4, "refused tasks change nothing");
        for good in ["0,30 8-18/2 1,15 */3 1-5 x", "59 23 31 12 7 x", "* * * * * x"] {
            assert!(cron_field(good.split(' ').next().unwrap(), 0, 59), "{good}");
        }
        assert!(cron_field("8-18/2", 0, 23) && cron_field("*/3", 1, 12) && cron_field("1-5", 0, 7));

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
    fn a_stored_task_the_checks_now_refuse_does_not_keep_the_site_locked() {
        let (mut sys, cfg) = (Fake::default(), config());
        apply(&mut sys, &cfg, Action::Create, &svc(7, "example.org")).unwrap();
        apply(&mut sys, &cfg, Action::Suspend, &svc(7, "example.org")).unwrap();
        let mut paid = svc(7, "example.org");
        paid.data = json!({ "Scheduled task": "*/60 * * * * php x.php" });
        apply(&mut sys, &cfg, Action::Unsuspend, &paid).unwrap();
        let conf = sys.files["/etc/nginx/sites-enabled/webnoobs-wn7.conf"].clone();
        assert!(!conf.contains("return 503"), "{conf}");
    }

    #[test]
    fn an_account_without_its_site_does_not_take_a_domain_back() {
        let (mut sys, cfg) = (Fake::default(), config());
        apply(&mut sys, &cfg, Action::Create, &svc(7, "example.org")).unwrap();
        // A terminate that stopped half-way: the site is gone, the user is not. The name went to another account.
        let conf = sys.files.remove(VHOST).unwrap();
        sys.files.insert(VHOST.replace("wn7", "wn8"), conf);
        for action in [Action::Suspend, Action::Unsuspend, Action::Renew] {
            assert!(apply(&mut sys, &cfg, action, &svc(7, "example.org")).is_err());
        }
        let mut add = svc(7, "example.org");
        (add.custom_action, add.custom_input) = ("add-domain".into(), "shop.example.com".into());
        assert!(apply(&mut sys, &cfg, Action::Custom, &add).is_err());
        assert!(!sys.files.contains_key(VHOST));
    }

    #[test]
    fn the_list_of_backups_stays_short() {
        let (mut sys, cfg) = (Fake::default(), config());
        for n in 0..500 {
            sys.files.insert(format!("/var/www/wn7/backups/site-20260101-{n:06}.tar.gz"), String::new());
        }
        let listed = backups(&mut sys, &Account::new(&cfg, 7).unwrap());
        assert_eq!((listed.len(), listed[0].as_str()), (20, "site-20260101-000499.tar.gz"));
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
        assert!(sys.log.contains(&"setquota -u wn7 512000 512000 100000 100000 /var/www".to_string()), "{:?}", sys.log);

        // A plan change sets the new plan's limit; a plan without one lifts it. The rest of the data stays.
        order.data = data;
        order.config = json!({ "disk_mb": 2000 });
        let bigger = apply(&mut sys, &cfg, Action::Change, &order).unwrap().unwrap();
        assert_eq!((bigger["Disk space"].as_str(), bigger["User"].as_str()), (Some("2000 MB"), Some("wn7")));
        assert_eq!(sys.log.last().unwrap(), "setquota -u wn7 2048000 2048000 400000 400000 /var/www");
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

        // Only the PHP pool differs from what this version writes: it is rewritten as well.
        let pool = sys.files.keys().find(|path| path.contains("wn7") && path != &VHOST && path.ends_with(".conf") && path.contains("pool")).cloned().expect("the account's pool file");
        let now_pool = sys.files[&pool].clone();
        sys.files.insert(pool.clone(), now_pool.replace("Changes are overwritten.", "Old."));
        refresh_sites(&mut sys, &cfg).unwrap();
        assert_eq!(sys.files[&pool], now_pool);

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

        // A site that is running keeps its configuration when a later change is rejected.
        sys.nginx_broken = false;
        apply(&mut sys, &cfg, Action::Create, &svc(7, "example.org")).unwrap();
        let running = sys.files[VHOST].clone();
        sys.nginx_broken = true;
        let err = apply(&mut sys, &cfg, Action::Suspend, &svc(7, "example.org")).unwrap_err();
        assert!(format!("{err:#}").contains("keeps the one it had"));
        assert_eq!(sys.files[VHOST], running);
    }

    #[test]
    fn a_certificate_of_the_operator_is_not_a_clients() {
        let (mut sys, mut cfg) = (Fake::default(), config());
        cfg.certbot_email = "admin@example.net".into();
        sys.files.insert("/etc/letsencrypt/live/mail.example.net/fullchain.pem".into(), "cert".into());
        assert!(apply(&mut sys, &cfg, Action::Create, &svc(12, "mail.example.net")).is_err());
        assert!(!sys.users.contains("wn12"), "nothing was made");
        assert!(sys.files.contains_key("/etc/letsencrypt/live/mail.example.net/fullchain.pem"));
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
        for name in sys.list(&cfg.nginx_dir) {
            retry_certificate(&mut sys, &cfg, &name).unwrap();
        }
        let vhost = &sys.files[VHOST];
        assert!(vhost.contains("listen 443 ssl;") && vhost.contains("ssl_certificate /etc/letsencrypt/live/example.org/fullchain.pem;"));
        assert!(vhost.contains("return 301 https://$host$request_uri;") && vhost.contains("location ^~ /.well-known/acme-challenge/ { root /var/lib/webnoobs/acme; }"));
        assert_eq!(vhost.matches("server_name example.org www.example.org;").count(), 2);
        let before = sys.log.len();
        for name in sys.list(&cfg.nginx_dir) {
            retry_certificate(&mut sys, &cfg, &name).unwrap();
        }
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
        // A site from before the checks moved: the vhost and certbot's renewal file follow, once.
        let old = sys.files[VHOST].replace("/var/lib/webnoobs/acme", "/var/www/wn7/public");
        sys.files.insert(VHOST.into(), old);
        for name in sys.list(&cfg.nginx_dir) {
            retry_certificate(&mut sys, &cfg, &name).unwrap();
        }
        assert!(sys.files[VHOST].contains("location ^~ /.well-known/acme-challenge/ { root /var/lib/webnoobs/acme; }"));
        assert!(sys.log.iter().any(|l| l.ends_with("sh s#/var/www/wn7/public#/var/lib/webnoobs/acme# /etc/letsencrypt/live/../renewal/example.org.conf")), "{:?}", sys.log);
        let before = sys.log.len();
        for name in sys.list(&cfg.nginx_dir) {
            retry_certificate(&mut sys, &cfg, &name).unwrap();
        }
        assert_eq!(sys.log.len(), before);
        // The same when the agent's start rewrites the site first.
        let old = sys.files[VHOST].replace("/var/lib/webnoobs/acme", "/var/www/wn7/public");
        sys.files.insert(VHOST.into(), old);
        refresh_sites(&mut sys, &cfg).unwrap();
        assert!(sys.log.last().unwrap().ends_with("renewal/example.org.conf") && sys.files[VHOST].contains("root /var/lib/webnoobs/acme;"), "{:?}", sys.log.last());

        apply(&mut sys, &cfg, Action::Suspend, &svc(7, "example.org")).unwrap();
        assert!(sys.files[VHOST].contains("listen 443 ssl;") && sys.files[VHOST].contains("return 503"));
        assert!(sys.sql.ends_with("ALTER USER IF EXISTS 'wn7'@'localhost' ACCOUNT LOCK;\nKILL USER 'wn7'@'localhost';\n"));
        apply(&mut sys, &cfg, Action::Unsuspend, &svc(7, "example.org")).unwrap();
        assert!(sys.sql.ends_with("ACCOUNT UNLOCK;\n"));

        // Terminating removes database and certificate; a repeat must not touch the certificate
        // that by then belongs to the domain's next owner.
        apply(&mut sys, &cfg, Action::Terminate, &svc(7, "example.org")).unwrap();
        assert!(sys.sql.ends_with("ALTER USER IF EXISTS 'wn7'@'localhost' ACCOUNT LOCK;\nKILL USER 'wn7'@'localhost';\nSET SESSION lock_wait_timeout = 60;\nSET SESSION foreign_key_checks = 0;\nDROP DATABASE IF EXISTS `wn7`;\nDROP USER IF EXISTS 'wn7'@'localhost';\n"));
        assert!(!sys.files.contains_key("/etc/letsencrypt/live/example.org/fullchain.pem"));
        apply(&mut sys, &cfg, Action::Create, &svc(8, "example.org")).unwrap();
        assert!(sys.files["/etc/nginx/sites-enabled/webnoobs-wn8.conf"].contains("listen 443 ssl;"));
        apply(&mut sys, &cfg, Action::Terminate, &svc(7, "example.org")).unwrap();
        assert!(sys.files.contains_key("/etc/letsencrypt/live/example.org/fullchain.pem"));

        // A terminate that stopped half-way (vhost gone, certificate and home still there) finishes on its repeat.
        apply(&mut sys, &cfg, Action::Create, &svc(9, "again.org")).unwrap();
        assert!(sys.files.contains_key("/etc/letsencrypt/live/again.org/fullchain.pem"));
        sys.files.remove("/etc/nginx/sites-enabled/webnoobs-wn9.conf");
        apply(&mut sys, &cfg, Action::Terminate, &svc(9, "again.org")).unwrap();
        assert!(!sys.files.contains_key("/etc/letsencrypt/live/again.org/fullchain.pem"));
        assert!(sys.log.contains(&"rm -rf --one-file-system -- /var/www/wn9".to_string()));
        // An order that was never set up: the name its client typed is no reason to delete a certificate.
        sys.files.insert("/etc/letsencrypt/live/mail.example.net/fullchain.pem".into(), "cert".into());
        apply(&mut sys, &cfg, Action::Terminate, &svc(12, "mail.example.net")).unwrap();
        assert!(sys.files.contains_key("/etc/letsencrypt/live/mail.example.net/fullchain.pem"));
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
        // No mail for a domain whose owner has not named this account in its DNS.
        sys.unproven = true;
        for (action, input) in [("add-mailbox", "info@example.org"), ("add-forward", "*@example.org kim@elsewhere.test")] {
            let err = custom(&mut sys, &cfg, 7, "example.org", action, input, &data).unwrap_err().to_string();
            assert!(err.contains("TXT record _webnoobs.example.org to webnoobs-verify=wn7"), "{err}");
        }
        assert!(!sys.files.contains_key("/etc/webnoobs-mail/domains"), "nothing reached the mail tables");
        sys.unproven = false;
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
        sys.log.clear();
        let data = custom(&mut sys, &cfg, 7, "example.org", "add-domain", "shop.example.com", &data).unwrap().unwrap();
        // A domain changes nothing for PHP, and reloading PHP ends every account's running requests.
        assert!(sys.log.iter().any(|l| l.contains("reload nginx")) && !sys.log.iter().any(|l| l.contains("reload php")), "{:?}", sys.log);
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
        assert!(sys.log.iter().any(|l| l.starts_with("sh -c set -e; umask 077; user=$1; home=$2; mkdir -p /var/lib/webnoobs-agent/dumps; tmp=/var/lib/webnoobs-agent/dumps/$user") && l.ends_with("sh wn7 /var/www/wn7")), "{:?}", sys.log);

        // Additional databases: the account's own names only, granted to its user, part of the backup.
        let shop = custom(&mut sys, 7, "example.org", "add-database", " shop ", &data).unwrap().unwrap();
        assert_eq!(shop["More databases"], "wn7_shop");
        assert!(sys.sql.ends_with("CREATE DATABASE IF NOT EXISTS `wn7_shop`;\nGRANT ALL PRIVILEGES ON `wn7\\_shop`.* TO 'wn7'@'localhost';\n"), "{}", sys.sql);
        let both = custom(&mut sys, 7, "example.org", "add-database", "blog2", &shop).unwrap().unwrap();
        assert_eq!(both["More databases"], "wn7_shop, wn7_blog2");
        for bad in ["", "Shop", "a-b", "a`; DROP DATABASE mysql; --", "x".repeat(17).as_str(), "shop"] {
            assert!(custom(&mut sys, 7, "example.org", "add-database", bad, &both).is_err(), "{bad}");
        }
        custom(&mut sys, 7, "example.org", "backup", "", &both).unwrap();
        assert!(sys.log.iter().any(|l| l.starts_with("sh -c set -e; umask 077; user=$1; home=$2; mkdir -p /var/lib/webnoobs-agent/dumps; tmp=/var/lib/webnoobs-agent/dumps/$user") && l.ends_with("sh wn7 /var/www/wn7 wn7_shop wn7_blog2")), "{:?}", sys.log);
        // A list the core sends back with foreign names in it reaches no other database.
        let mut forged = both.clone();
        forged["More databases"] = json!("wn7_shop, wn8_shop, mysql, wn7_x`y, wn71");
        assert_eq!(more_databases("wn7", &forged), ["wn7_shop"]);
        assert!(custom(&mut sys, 7, "example.org", "remove-database", "blog", &both).is_err());
        let one = custom(&mut sys, 7, "example.org", "remove-database", "shop", &both).unwrap().unwrap();
        assert_eq!(one["More databases"], "wn7_blog2");
        assert!(sys.sql.contains("DROP DATABASE IF EXISTS `wn7_shop`;"));
        let none = custom(&mut sys, 7, "example.org", "remove-database", "blog2", &one).unwrap().unwrap();
        assert!(none.get("More databases").is_none());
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
        assert!(import.starts_with("runuser -u wn7 -- sh -c read -r MYSQL_PWD;") && import.contains("mysql -u \"$2\" \"$db\" < \"$file\""), "{import}");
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
        // The account has another domain already, and one certificate covers both: it is named too.
        assert!(err.to_string().contains("together with this account's other domains (shop.example.com)"), "{err}");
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
