# webnoobs-agent

Runs as root on a Linux web server and creates web space for webnoobs services: per service a
system user `wn<id>`, the directory `<WEB_ROOT>/wn<id>/public`, an nginx vhost for the ordered
domain and, optionally, a PHP-FPM pool running as that user, a MariaDB/MySQL database, a
Let's Encrypt certificate and mailboxes. It speaks the HTTP module protocol
(`docs/plugins.md`) and keeps no state of its own.

A site takes uploads up to 64 MB. With PHP, an address that is no file goes to the site's
`public/index.php` (what WordPress, Laravel and the like need for their own addresses); without an
`index.php` it is a 404. Files and folders whose name starts with a dot (`.env`, `.git`) are not
handed out, except `.well-known`. After an update, the agent rewrites the sites it finds with an
older configuration when it starts.

| Action | Effect |
|---|---|
| create | user, directory, vhost, PHP pool, database, certificate; returns the logins and the SFTP address |
| suspend | login and database locked, PHP stopped, the site answers 503 |
| unsuspend | everything back |
| password | new SFTP password (the database password stays: the site's configuration holds a copy) |
| change | sets the new plan's disk limit (see `QUOTA_FILESYSTEM`) |
| custom `backup` | packs the account's files and a database dump into `backups/site-<date>-<time>.tar.gz` in the account (download by SFTP); the three newest are kept. The dump is written to `database.sql` in the home directory for that moment, so backup and restore refuse while the client keeps a file of that name |
| custom `restore-backup` | unpacks one of those over the account's files and loads its database dump, with the client's own rights; files made since the backup stay |
| custom `usage` | measures how much disk space the account uses and shows it on the service page |
| custom `set-cron`, `remove-cron` | the account's scheduled task: five cron time fields and a command (`*/15 * * * * php public/cron.php`), run as the account's user in its home directory; one per account; off while suspended |
| custom `set-ssh-key`, `remove-ssh-key` | the client's public SSH key for SFTP, in place of or next to the password: one key per account, limited to file transfer, written with the account's own rights; a suspended account's key is refused like its password |
| custom `new-database-password` | a new password for the account's database user; the client then updates their site's configuration |
| custom `add-database`, `remove-database` | up to ten more databases per account, named after it (`wn7_shop`), for the account's database user; backups hold them (`database-shop.sql`) and a restore loads them; removed with the account |
| custom `add-domain` / `remove-domain` | the client adds or removes additional domains on the service page; once the site has its certificate, a domain must already point at the server, or it is refused; before that it is taken as entered, and a name that does not point here keeps the account from getting its certificate until it is removed |
| custom `add-mailbox`, `new-mailbox-password`, `add-forward`, `remove-mailbox` | mailboxes at the account's domains (`info@example.org`), each with a generated password shown on the service page, and forwarding addresses; see *Mailboxes* |
| terminate | vhost, pool, user, all files, mailboxes, database and certificate are deleted |

## Setup

```
cargo build --release -p webnoobs-agent
AGENT_SECRET=$(openssl rand -hex 32) PHP_POOL_DIR=/etc/php/8.2/fpm/pool.d \
PHP_RELOAD="systemctl reload php8.2-fpm" PUBLIC_HOST=web1.example.net ./target/release/webnoobs-agent
```

In webnoobs: add `panel https://web1.example.net/agent <AGENT_SECRET>` under *Settings → HTTP modules* and
create a product with module `http:panel` and the order question `Domain`.

| Variable | Default | Meaning |
|---|---|---|
| `AGENT_SECRET` | – | Shared secret, at least 32 characters. Required |
| `AGENT_BIND` | `127.0.0.1:8090` | Listen address. Plain HTTP: put a TLS reverse proxy or VPN in front. On a server with hosting accounts a port below 1024 (e.g. `127.0.0.1:809`) is safer: only root can take such a port, so no account can grab it in the moment the agent restarts |
| `WEB_ROOT` | `/var/www` | Parent of the account directories |
| `NGINX_DIR` | `/etc/nginx/sites-enabled` | Where vhost files go; nginx must include `*.conf` from here |
| `NGINX_USER` | `www-data` | User nginx workers run as |
| `NGINX_RELOAD` | `systemctl reload nginx` | Shell command |
| `PHP_POOL_DIR` | empty | PHP-FPM pool directory; empty disables PHP |
| `PHP_SOCKET_DIR` | `/run/php` | Where pool sockets are created |
| `PHP_RELOAD` | empty | Shell command that reloads PHP-FPM. Run when an account's pool changes (create, suspend, unsuspend, terminate). Set `process_control_timeout = 10s` under `[global]` in `php-fpm.conf`: with its default of 0 a reload ends the requests PHP is working on at once, every account's |
| `PUBLIC_HOST` | `localhost` | Host name shown to clients for SFTP |
| `QUOTA_FILESYSTEM` | empty | Mount point of the filesystem that holds `WEB_ROOT`, with user quotas switched on (`usrquota`, package `quota`). Then a product's module configuration `{"disk_mb": 25000}` limits its accounts' files to 25 GB and to 200 files per MB (5 million here), and a plan change sets the new plan's limits. Empty: no limits |
| `CRON_DIR` | `/etc/cron.d` | Where cron reads job files. Empty: clients get no scheduled tasks |
| `MYSQLDUMP` | `mysqldump --single-transaction --routines --events` | Shell command that dumps a database (name appended) as database admin; used for backups |
| `MYSQL` | empty | Shell command that runs SQL from stdin as database admin, e.g. `mariadb` or `mysql`. Empty disables databases. No password in this or in `MYSQLDUMP`: every account on the server can read the command lines of running programs. Use the socket login of root, or `/root/.my.cnf` |
| `CERTBOT_EMAIL` | empty | Contact address for Let's Encrypt. Set it to switch on HTTPS; needs `certbot` installed |
| `CERT_DIR` | `/etc/letsencrypt/live` | Where certbot keeps certificates |
| `HTTP2` | empty | HTTP/2 on the HTTPS sites: `on` for nginx from 1.25.1 (Debian 13), `listen` for older ones (Debian 12); empty leaves HTTP/1.1. Existing sites follow when the agent is restarted |
| `MAIL_DIR` | empty | Where the mailbox tables for Postfix and Dovecot are kept: `/etc/webnoobs-mail` after `mail/setup.sh`. Empty: no mailboxes |
| `MAIL_UPDATE` | empty | Shell command run after the tables changed: `postmap /etc/webnoobs-mail/mailboxes /etc/webnoobs-mail/domains /etc/webnoobs-mail/forwards` |
| `TXT_LOOKUP` | `dig +short +time=3 +tries=1 TXT` | Shell command that prints a name's DNS TXT records (name appended); `dig` is in the package `dnsutils` (Debian 12) or `bind9-dnsutils` (Debian 13). Used for the proof of a domain, see Mailboxes. Empty: domains are taken on trust |

### HTTPS

With `CERTBOT_EMAIL` set, a new site first goes up on port 80, then the agent asks Let's Encrypt
for a certificate (`certbot certonly --webroot`, for the domain and `www.` if both resolve, else
the domain alone) and switches the site to HTTPS with a redirect from HTTP. If the domain does
not point at the server yet, the site stays on HTTP and the agent tries again every hour.
The files Let's Encrypt asks for are served from `/var/lib/webnoobs/acme`, a folder of root's, for
every site: certbot runs as root and must not write into a folder a client controls.

Sites that got their certificate from an older agent still check in the account's own folder.
The agent moves them within an hour of its start: it rewrites the site and the folder in certbot's
renewal file (`/etc/letsencrypt/renewal/<domain>.conf`), so renewals keep working.

Renewal is certbot's own job (its package installs a timer). Make nginx pick up renewed
certificates:

```
echo 'deploy-hook = systemctl reload nginx' >> /etc/letsencrypt/cli.ini
```

A site's PHP errors are written to `php-error.log` in the account's home directory, where the
client reads them by SFTP. The file is the client's own: it counts towards their disk space, and
they empty or delete it themselves.

Accounts have no shell. For SFTP access add to `sshd_config`:

```
Match Group webnoobs
    ForceCommand internal-sftp
    AllowTcpForwarding no
    AllowStreamLocalForwarding no
    X11Forwarding no
    PermitTunnel no
    PasswordAuthentication yes
    AuthorizedKeysFile .ssh/authorized_keys
```

The last line matters too: sshd also reads `.ssh/authorized_keys2` by default, a file the
panel neither shows nor removes. On a server set up before this line was here, add it by hand.

The three "no" lines matter: without them an account's login, though it gets no shell, can open
tunnels into the server (services that listen on localhost only) and out to the Internet.

### Mailboxes

With Postfix and Dovecot on the server (Debian 12 or 13: `apt install postfix dovecot-imapd
dovecot-lmtpd`), clients create mailboxes at their domains themselves. Run `sh mail/setup.sh`
once as root, restart both, and start the agent with `MAIL_DIR` and `MAIL_UPDATE` as in the table
above. The script and `mail/dovecot.conf` are short; read them before running them on a server
that already handles mail.

- A domain has to be proven before it gets mail addresses, because anyone can type any domain
  into an order: its DNS needs the TXT record `_webnoobs.<domain>` with the value
  `webnoobs-verify=<account>` (for example `webnoobs-verify=wn7`). The agent asks for it with
  `TXT_LOOKUP` whenever a mailbox or forwarding address is added, and the refusal tells the
  client the exact record. Without this check a client could claim someone else's domain and get
  the mail this server sends there. Addresses that exist already stay as they are.
- Postfix takes mail for the mailboxes' domains on port 25, refuses addresses that do not exist
  and hands the rest to Dovecot. Owners send on port 587: encrypted, logged in, and only under
  their own address. That rule is for port 587 only: a site's PHP `mail()` hands its mail
  to the server directly and can name any sender, another client's domain included. Where that
  matters, limit local submission in Postfix (`authorized_submit_users`, for the `sendmail`
  command), close the local port 25 to accounts (Postfix relays for the server itself:
  `nft add rule inet webnoobs out oifname lo tcp dport 25 meta skuid 2000000-4294967294 reject`,
  in the table of the next section) and have sites send through port 587 with a mailbox.
- Dovecot stores the mail in the account's home (`mail/<domain>/<name>/Maildir`), as the
  account's user. So mail counts towards the disk quota, is part of the account's backups and
  goes when the account is terminated. Clients read it over IMAP (port 993).
- A forwarding address passes its mail on to one other address, anywhere, and keeps no copy.
  `*@example.org` as the address is the domain's catch-all: it forwards whatever no mailbox or
  other forwarding address of that domain takes.
  Mail forwarded to other providers can fail their SPF check, since it still names its original
  sender; `postsrsd` solves that if clients forward a lot.
- A suspended account's mailboxes still take mail, but nobody can log in to read or send.
- Passwords are generated; Dovecot gets a salted SHA-512 hash, in a directory only root and
  Dovecot can read. Dovecot slows down addresses that guess passwords (its default).
- The domain's MX record has to point at the server; that is the client's DNS. For mail that
  arrives elsewhere, set up SPF and DKIM (OpenDKIM or rspamd) yourself, and give Postfix and
  Dovecot a real certificate for the server's name: the agent does none of that.
- Dovecot 2.4 (Debian 13) writes its settings differently from 2.3 (Debian 12): the script installs
  `mail/dovecot-2.4.conf` or `mail/dovecot.conf` to match. Both keep the mail in the same place.

### On a server with hosting accounts

Three settings of the server that the agent cannot make for you:

- **Keep the accounts away from the agent's port.** The agent listens on the loopback address,
  and every hosting account can connect to that (from PHP or a scheduled task). Requests without
  the secret are refused, but nothing stops an account from opening connections and leaving them
  open until the agent has no room for billing's. Let only root and whoever talks to the agent
  locally (the reverse proxy; the billing core if it runs on this machine) reach the port, for
  example with nftables:

  ```
  nft add table inet webnoobs
  nft add chain inet webnoobs out '{ type filter hook output priority 0; }'
  nft add rule inet webnoobs out oifname lo tcp dport 8090 meta skuid != { root, www-data } reject
  ```

  Make the rule permanent the way your distribution does it (`/etc/nftables.conf`).
- **Long domain names.** nginx's default takes server names up to about 46 characters including
  `www.`; creating a site for a longer domain fails with "could not build server_names_hash".
  Set `server_names_hash_bucket_size 128;` in the `http` block of `nginx.conf`.
- **Mail for the system users.** If Postfix runs on the server (for PHP's `mail()`, say) and the
  mailbox setup of this agent is not installed, mail to `wn7@<host>` is delivered to the account,
  and a `~/.forward` or `~/.procmailrc` there can start programs, also for a suspended account.
  Switch that off:

  ```
  postconf -e "allow_mail_to_commands = alias" "allow_mail_to_files = alias" "mailbox_command ="
  ```

## Limits

At its first start the agent writes `/etc/security/limits.d/webnoobs.conf`: 1000 programs at a
time for each hosting account. Change the number there if you like; the agent leaves an existing
file alone (one that still holds the 200 of earlier versions is replaced). It holds for SFTP
logins, scheduled tasks and the agent's own helpers, and every open IMAP connection to one of
the account's mailboxes counts as one of its programs. What PHP code
starts is not counted by it (PHP-FPM starts its workers itself); there the `TasksMax` of the
PHP-FPM unit is the limit, for all accounts together.

One database and one scheduled task per account. At most 200 mail addresses per account, or the number a product's module configuration names (`{"mail_addresses": 5}`). No webmail, spam filter or
choice of PHP version. Disk quotas do not count
the database. Passwords are stored in the billing database so the client can read them; clients can
have a new SFTP password generated, but not choose one. The agent itself speaks plain HTTP: put a
TLS reverse proxy or a VPN between it and the billing core. Let the proxy wait as long as billing
does, two minutes (nginx: `proxy_read_timeout 130s;`, its default is one): a proxy that gives up
sooner reports a failure to billing for an action the agent then still carries out, and the
answer of a long one (a new password after a large backup ahead of it) is lost.

## Testing

`cargo test -p webnoobs-agent` runs against a fake system. The real thing, in a container with
nginx, PHP-FPM, MariaDB, Postfix and Dovecot (certbot is replaced by a script that checks the HTTP challenge and
writes a self-signed certificate, so everything but Let's Encrypt itself is exercised):

```
docker build -f agent/e2e/Dockerfile -t webnoobs-agent-e2e . && docker run --rm webnoobs-agent-e2e
# also test disk quotas (needs a filesystem of its own, hence privileged):
docker run --rm --privileged webnoobs-agent-e2e
```
