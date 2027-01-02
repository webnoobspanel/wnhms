# Running webnoobs on a server

> **Status: under active development. Not production-ready.** Use it in development, testing and
> evaluation environments only. Do not run live billing, real customer data or live hosting on
> it. Features, APIs and data formats may still change, there is no tagged release, and it has
> had no independent security review.

One binary, three directories (`templates`, `static`, `locales`) and one SQLite file. Put a
reverse proxy with TLS in front; webnoobs itself speaks plain HTTP on localhost.

## systemd

```
# /etc/systemd/system/webnoobs.service
[Unit]
Description=webnoobs billing
After=network.target

[Service]
User=webnoobs
WorkingDirectory=/opt/webnoobs
Environment=DATABASE_URL=sqlite:///var/lib/webnoobs/webnoobs.db
Environment=BIND=127.0.0.1:8080
Environment=BASE_URL=https://billing.example.com
Environment=DEFAULT_LANG=de
ExecStart=/opt/webnoobs/webnoobs
Restart=on-failure
NoNewPrivileges=true
ProtectSystem=strict
ReadWritePaths=/var/lib/webnoobs

[Install]
WantedBy=multi-user.target
```

`/opt/webnoobs` holds the binary and the three directories. `BASE_URL` must be exactly the
address browsers use: form posts from anywhere else are refused, and with `https://` the session
cookie is marked Secure and browsers are told to use HTTPS only for this host for a year
(`Strict-Transport-Security`). Pages are sent with `Cache-Control: no-store`, so neither the
browser nor a caching proxy in front keeps invoices or addresses; only `/static/` files are cached.

## nginx in front

```
# Plain HTTP only sends people on to HTTPS; webnoobs then tells their browsers to stay there.
server {
    listen 80;
    server_name billing.example.com;
    return 301 https://$host$request_uri;
}

server {
    listen 443 ssl;
    server_name billing.example.com;
    ssl_certificate     /etc/letsencrypt/live/billing.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/billing.example.com/privkey.pem;

    # Slow down password guessing and signup bots (webnoobs itself throttles per account only).
    # In the http block: limit_req_zone $binary_remote_addr zone=auth:10m rate=10r/m;
    location ~ ^/(login|register|forgot|cancel) { limit_req zone=auth burst=10 nodelay; proxy_pass http://127.0.0.1:8080; }
    # Files attached to tickets may be 5 MB; nginx alone would stop at 1 MB.
    client_max_body_size 6m;
    location / { proxy_pass http://127.0.0.1:8080; }
}
```

`GET /health` answers `ok` while the server and its database work; point your uptime monitor at it.
While a background job fails (billing run, mail queue, event webhook) it answers `failing: <job>`
instead, still with status 200: let the monitor look for the word `ok` to hear about that too.

## Backups

```
webnoobs backup /var/backups/webnoobs-$(date +%F).db
```

writes a consistent copy while the server runs (the file must not exist yet). The copy, like the
database itself, is readable for its owner only: it holds every client's data and the secrets of
your hosting servers. Keep it that way when you move it, above all on a server that also hosts
sites, where every hosting account can read what is open to all. Run it from cron
with the same `DATABASE_URL` and keep the copies somewhere else. To restore, stop the server and
put a copy in place of the database file.

## The first admin

Register in the browser, then `webnoobs admin you@example.com`. After that: *Settings* (company,
tax, bank details, SMTP, legal pages), then *Products*.

## More than one hosting server

Each server runs its own agent and is one line under *Settings → HTTP modules* (`web1 https://…
secret`). A product creates its accounts on the module it names. When a server is full, add the
next one and point the product at it: new orders go there, and every running service stays with
the module that created it. An account you moved to another server by hand is handed over on its
service page (administration, *Provisioning module of this service*).

## Moving in from another system

Clients and their running services come in from CSV files, which every billing system and
spreadsheet can write (comma or semicolon separated, first line names the columns; UTF-8, or
the Windows encoding Excel saves "CSV" in):

```
webnoobs import clients clients.csv
webnoobs import services services.csv
```

| File | Columns |
|---|---|
| clients | `email`, `name`; optional `company`, `address`, `vat_id`, `country` (two letters, e.g. `AT`), `lang` (`en`, `de`, `de-du`) |
| services | `email`, `product` (the name of a product you created here first), `next_due` (`2027-03-31`; empty for one-time products); optional `label` (the domain), `price` (if it differs from the product's) |

- *Clients → Download all clients (CSV)* in the administration writes the clients file in this very
  format, and *Services → Download the running services (CSV)* the services file, so both can
  leave one installation and enter another. (The hosting accounts themselves do not move by this.)
- A file is imported whole or not at all; a line that does not fit is named with its number.
  What is already there is skipped, so a corrected file can be imported again.
- Imported clients have no password. They set one through "Forgot your password?" on the login
  page, which also proves the address is theirs; tell them so (*Emails* in the administration
  writes to all clients).
- Imported services are active and renew from `next_due` on: the first invoice here is their
  next renewal. Nothing is invoiced for the past, and no module is called: accounts on your
  servers stay as they are. A product with the `manual` module needs nothing more; for one with
  a module that creates accounts, the account has to exist where that module looks for it.
- Take a backup first, and try the files on a copy of the database.

## Updates

Replace the binary and the three directories, restart. Database changes are applied at start.
Take a backup first.
