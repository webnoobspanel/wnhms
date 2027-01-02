# webnoobs-agent

Runs as root on a Linux web server and creates web space for webnoobs services: per service a
system user `wn<id>`, the directory `<WEB_ROOT>/wn<id>/public`, an nginx vhost for the ordered
domain and, optionally, a PHP-FPM pool running as that user, a MariaDB/MySQL database, a
Let's Encrypt certificate and mailboxes. It speaks the HTTP module protocol
(`docs/plugins.md`) and keeps no state of its own.

| Action | Effect |
|---|---|
| create | user, directory, vhost, PHP pool, database, certificate; returns the logins and the SFTP address |
| suspend | login and database locked, PHP stopped, the site answers 503 |
| unsuspend | everything back |
| password | new SFTP password (the database password stays: the site's configuration holds a copy) |
| change | sets the new plan's disk limit (see `QUOTA_FILESYSTEM`) |
| custom `backup` | packs the account's files and a database dump into `backups/site-<date>-<time>.tar.gz` in the account (download by SFTP); the three newest are kept |
| custom `restore-backup` | unpacks one of those over the account's files and loads its database dump, with the client's own rights; files made since the backup stay |
| custom `usage` | measures how much disk space the account uses and shows it on the service page |
| custom `set-cron`, `remove-cron` | the account's scheduled task: five cron time fields and a command (`*/15 * * * * php public/cron.php`), run as the account's user in its home directory; one per account; off while suspended |
| custom `new-database-password` | a new password for the account's database user; the client then updates their site's configuration |
| custom `add-domain` / `remove-domain` | the client adds or removes additional domains on the service page; with HTTPS on, a domain must already point at the server |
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
| `AGENT_BIND` | `127.0.0.1:8090` | Listen address. Plain HTTP: put a TLS reverse proxy or VPN in front |
| `WEB_ROOT` | `/var/www` | Parent of the account directories |
| `NGINX_DIR` | `/etc/nginx/sites-enabled` | Where vhost files go; nginx must include `*.conf` from here |
| `NGINX_USER` | `www-data` | User nginx workers run as |
| `NGINX_RELOAD` | `systemctl reload nginx` | Shell command |
| `PHP_POOL_DIR` | empty | PHP-FPM pool directory; empty disables PHP |
| `PHP_SOCKET_DIR` | `/run/php` | Where pool sockets are created |
| `PHP_RELOAD` | empty | Shell command that reloads PHP-FPM |
| `PUBLIC_HOST` | `localhost` | Host name shown to clients for SFTP |
| `QUOTA_FILESYSTEM` | empty | Mount point of the filesystem that holds `WEB_ROOT`, with user quotas switched on (`usrquota`, package `quota`). Then a product's module configuration `{"disk_mb": 25000}` limits its accounts' files to 25 GB, and a plan change sets the new plan's limit. Empty: no limits |
| `CRON_DIR` | `/etc/cron.d` | Where cron reads job files. Empty: clients get no scheduled tasks |
| `MYSQLDUMP` | `mysqldump --single-transaction` | Shell command that dumps a database (name appended) as database admin; used for backups |
| `MYSQL` | empty | Shell command that runs SQL from stdin as database admin, e.g. `mariadb` or `mysql`. Empty disables databases |
| `CERTBOT_EMAIL` | empty | Contact address for Let's Encrypt. Set it to switch on HTTPS; needs `certbot` installed |
| `CERT_DIR` | `/etc/letsencrypt/live` | Where certbot keeps certificates |
| `MAIL_DIR` | empty | Where the mailbox tables for Postfix and Dovecot are kept: `/etc/webnoobs-mail` after `mail/setup.sh`. Empty: no mailboxes |
| `MAIL_UPDATE` | empty | Shell command run after the tables changed: `postmap /etc/webnoobs-mail/mailboxes /etc/webnoobs-mail/domains /etc/webnoobs-mail/forwards` |

### HTTPS

With `CERTBOT_EMAIL` set, a new site first goes up on port 80, then the agent asks Let's Encrypt
for a certificate (`certbot certonly --webroot`, for the domain and `www.` if both resolve, else
the domain alone) and switches the site to HTTPS with a redirect from HTTP. If the domain does
not point at the server yet, the site stays on HTTP and the agent tries again every hour.

Renewal is certbot's own job (its package installs a timer). Make nginx pick up renewed
certificates:

```
echo 'renew_hook = systemctl reload nginx' >> /etc/letsencrypt/cli.ini
```

Accounts have no shell. For SFTP access add to `sshd_config`:

```
Match Group webnoobs
    ForceCommand internal-sftp
    PasswordAuthentication yes
```

### Mailboxes

With Postfix and Dovecot on the server (Debian 12: `apt install postfix dovecot-imapd
dovecot-lmtpd`), clients create mailboxes at their domains themselves. Run `sh mail/setup.sh`
once as root, restart both, and start the agent with `MAIL_DIR` and `MAIL_UPDATE` as in the table
above. The script and `mail/dovecot.conf` are short; read them before running them on a server
that already handles mail.

- Postfix takes mail for the mailboxes' domains on port 25, refuses addresses that do not exist
  and hands the rest to Dovecot. Owners send on port 587: encrypted, logged in, and only under
  their own address.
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
- Dovecot 2.4 (Debian 13) has a new configuration syntax; `mail/dovecot.conf` is written for 2.3.

### On a server with hosting accounts

Two settings of the server that the agent cannot make for you:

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

## Limits

One database and one scheduled task per account. At most 200 mail addresses per account. No webmail, spam filter or
choice of PHP version. Disk quotas do not count
the database. Passwords are stored in the billing database so the client can read them; clients can
have a new SFTP password generated, but not choose one. The agent itself speaks plain HTTP: put a
TLS reverse proxy or a VPN between it and the billing core.

## Testing

`cargo test -p webnoobs-agent` runs against a fake system. The real thing, in a container with
nginx, PHP-FPM, MariaDB, Postfix and Dovecot (certbot is replaced by a script that checks the HTTP challenge and
writes a self-signed certificate, so everything but Let's Encrypt itself is exercised):

```
docker build -f agent/e2e/Dockerfile -t webnoobs-agent-e2e . && docker run --rm webnoobs-agent-e2e
# also test disk quotas (needs a filesystem of its own, hence privileged):
docker run --rm --privileged webnoobs-agent-e2e
```
