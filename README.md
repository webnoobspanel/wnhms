# webnoobs

WNHMS, the WebNoobs Hosting Management System. Website: [webnoobs.com](https://webnoobs.com).

> **Status: under active development. Not production-ready.** Use it in development, testing and
> evaluation environments only. Do not run live billing, real customer data or live hosting on
> it. Features, APIs and data formats may still change, there is no tagged release, and it has
> had no independent security review.

Billing and automation for hosting companies: clients, products, orders, invoices with VAT,
recurring billing, payment gateways, support tickets and automatic provisioning. A free
alternative to WHMCS, written in Rust. One binary, one SQLite file, no JavaScript.

The separate control panel for domains, mail, databases and files is
[webnoobspanel/panel](https://github.com/webnoobspanel/panel).

The repository holds three crates:

| Path | What it is |
|---|---|
| `.` | `webnoobs`, the billing core (web UI for clients and admins) |
| `agent/` | `webnoobs-agent`, runs on a hosting server and creates web space (see `agent/README.md`) |
| `crates/module/` | `webnoobs-module`, the protocol types and request signing for provisioning modules |

## Run it

```
cargo run                           # http://127.0.0.1:8080
cargo run -- admin you@example.com  # after registering: make that account an admin
cargo run -- cron                   # one billing run by hand (the server also runs it hourly)
cargo run -- no-2fa you@example.com # switch off two-factor login for someone who lost their app
cargo run -- backup copy.db         # a consistent copy of the database while the server runs
cargo run -- import clients c.csv   # move in from another system (see docs/deploy.md)
cargo test --workspace
```

Or in a container (data lives in the volume):

```
docker build -t webnoobs .
docker run -p 8080:8080 -v webnoobs-data:/data -e BASE_URL=http://localhost:8080 -e TZ=Europe/Berlin webnoobs
```

Then open `/admin/settings` and fill in company details, VAT rate, bank details and SMTP.

## Themes

Everything a client or admin sees comes from files, and a theme replaces any of them: the pages
(`templates/*.html`), the mails (`templates/mail/<language>/*.txt`), the invoice PDF's layout
(`templates/invoice.pdf.txt`) and the style sheet, fonts and images (`static/`).

A theme is a folder in `themes/` (or `THEME_DIR`):

```
themes/forest/
  templates/base.html     # replaces the built-in templates/base.html
  static/theme.css        # served as /static/theme.css
```

Choose it by name under `/admin/settings`. A file the theme does not have comes from the
built-in set, so a theme holds only what it changes and keeps working when webnoobs gains pages.
Inside a theme, `{% extends "default/base.html" %}` reaches the built-in file of that name:
`themes/forest` uses it to keep the page frame and add one style sheet with other colours. A
`static/app.css` in a theme replaces the built-in style sheet altogether. A theme's `locales/de.json`
(or any other language, `en.json` for the English texts) changes the wording: it lists only the
texts it rewords, with the English text as key like the files in `locales/`. The invoice PDF takes
its colours and font sizes from `! ` lines in `invoice.pdf.txt` (`! color 0.08 0.2 0.17`,
`! rule …`, `! title 19`, `! text 10`) and its logo from `! logo logo.jpg 120`: a JPEG file in the
theme's `static/` folder (RGB or grey, up to 1 MB), 120 points wide at the right margin, level with
the line that follows. Its typeface is Helvetica. Templates are read
once; restart the server after editing them. The e-invoice file is not themed: its format is
fixed by the standard.

What a theme author works with:

| File | What it is |
|---|---|
| `base.html` | The frame of every page: navigation, language switch, legal links. Blocks: `title`, `head` (empty, for a theme's own style sheets and icons), `main` |
| `store.html`, `order.html`, `cart.html` | The shop: products, the order form, the cart |
| `auth.html`, `forgot.html`, `reset.html` | Log in, register, new password |
| `dashboard.html`, `service.html`, `invoice.html`, `ticket.html`, `profile.html`, `cancel.html`, `news.html` | The client area |
| `admin/*.html` | The administration; `admin/base.html` is its frame (block `admin`) |
| `_macros.html` | Shared pieces: the pager and status filter of the list pages, the status badge |
| `mail/<language>/*.txt` | The mails: the first line is the subject, the rest the text |
| `invoice.pdf.txt` | The invoice PDF, as marked lines (see the head of `src/pdf.rs`) |

Every page knows `site` (the company name), `user`, `theme`, `lang`, `languages` and
`legal_links`. `{{ _("Text") }}` translates, `|money` formats cents, `|date` a date and `|label`
translates a value such as a status. The built-in files show which values each page gets; copy
one into the theme and change it. Templates are [MiniJinja](https://docs.rs/minijinja) (Jinja2 syntax).

## Configuration

Process settings come from the environment:

| Variable | Default | Meaning |
|---|---|---|
| `DATABASE_URL` | `sqlite://webnoobs.db` | SQLite database file, created on first start |
| `BIND` | `127.0.0.1:8080` | Address to listen on |
| `BASE_URL` | `http://<BIND>` | Public origin, used in links in mails. Form posts are accepted from it and from the host a request itself names; other origins are refused (CSRF check). With `https://` the session cookie is marked Secure |
| `TEMPLATE_DIR` | `templates` | The built-in templates |
| `THEME_DIR` | `themes` | Where themes live (see "Themes") |
| `STATIC_DIR` | `static` | Stylesheet and fonts |
| `LOCALE_DIR` | `locales` | Translation files, read at start |
| `TZ` | the system's | Time zone for invoice dates, due dates and service periods, e.g. `Europe/Berlin` (needs the system's time zone data; the container image has it). Clock times shown on pages are UTC and say so |
| `DEFAULT_LANG` | `en` | Language for visitors whose browser asks for none we have, for the activity log and for mails to the team |

Everything else (company, tax, mail, gateways, modules) is set in the admin UI and stored in the database.

Run it behind a TLS-terminating reverse proxy and rate-limit `/login`, `/register`, `/forgot` and `/cancel` there
(`docs/deploy.md` has the nginx lines).

## How billing works

- An order creates a *pending* service and an invoice due in 7 days. Paying it activates the service
  through the product's provisioning module.
- If the module cannot set up a paid order or apply a paid plan change (its server is down), the
  hourly run tries again until it works; the client does not have to order or pay twice.
- 14 days before a service is due, the renewal invoice is created; services of one client due on
  the same day share one invoice. Reminders go out 1 and 5 days after the due date, the service
  is suspended after 7 days and unsuspended on payment.
- Cancelling an unpaid renewal invoice does not give the period away: while the service runs, the
  next billing run invoices it again. To waive a period, move the service's due date instead.
- Clients can cancel to the end of the paid period. Unpaid orders expire after 14 days.
- An order asks a client without a postal address for one and keeps it in the profile. Above
  250 EUR an order is refused without it: German law wants the recipient's address on such an
  invoice (§ 14 UStG; up to 250 EUR it is a "Kleinbetragsrechnung" and needs none).
- Suspended, unpaid services are only terminated automatically if `terminate_days` is set.
  The client is told the day by mail when the service is suspended, and once more three days
  before it.
- Prices are gross. Each invoice stores the VAT rate and amount valid when it was created.
- Each invoice item stores a copy of the product description (one feature per line) and the
  service period, so an invoice says exactly what was delivered and when, even after the product
  changes. Write product descriptions accordingly: "6 GB RAM", "4 cores", "80 GB SSD".
- German small businesses (Kleinunternehmer, § 19 UStG) switch on "Small business" in the
  settings: new invoices then carry no VAT and print the § 19 note. Earlier invoices keep theirs.
- A client can name a second address for invoices (their bookkeeping) in the profile: the
  mails about invoices go there as well, with the PDF.
- Every invoice and cancellation document is also a PDF file: a download link on its page, and
  attached to the mails about it (new invoice, payment, reminder, cancellation), in the client's
  language.
- E-invoices: every invoice and cancellation document is also an XRechnung file (EN 16931, UBL),
  the structured invoice German law requires between businesses. Clients download it from the
  invoice page, and mails to clients with a company name carry it next to the PDF. It needs the
  company's phone number and country in the settings, and addresses whose last line is postcode
  and city; an invoice page tells the admin what is missing. Public authorities enter their
  Leitweg-ID in the profile. A client abroad without a VAT ID enters the country there too. The files pass the official KoSIT
  validator (XRechnung 3.0.2) for standard VAT, small business, reverse charge and cancellations.
- An invoice is never edited or deleted. Cancelling one (unpaid, or paid for a refund) writes a
  cancellation document with its own number and negated amounts. Once an invoice is paid or
  cancelled it keeps the seller and buyer details of that moment. A payment made through Stripe
  is sent back by Stripe when its invoice is cancelled, one from the client's credit goes back
  to the credit; other payments you send back yourself.
- Part of a paid invoice can be given back (an outage, a price agreed later): the admin enters
  the amount and what it is for, and a correction document with its own number covers exactly
  that amount, VAT share included. The invoice stays paid. Money paid from credit goes back to
  the credit, a Stripe payment is refunded in part by Stripe, anything else you send yourself.
- Bank transfers are booked from the statement: paste its lines under *Invoices → Book bank
  transfers*, and every open invoice whose number and exact amount stand on one line is marked as
  paid; the rest is shown back for booking by hand.
- The PDF of an open invoice prints the bank details from the settings and the payment reference.
- Cart: clients put several products aside and order them together, with one invoice and one
  payment for all of them.
- With an IBAN in the bank details, an open invoice carries a QR code that banking apps read the
  whole transfer from (EPC "GiroCode": payee, IBAN, amount, invoice number), on its page and in
  the PDF.
- Products can sit in shop categories. Promo codes take a percentage off an order's first invoice.
- *Reports* shows invoiced and received amounts per month and exports each month's documents as
  CSV for bookkeeping.

## What else it does

- SEPA direct debit: clients give a mandate in their profile (IBAN is checked), invoices
  announce the debit, and *Direct debits* makes the collection file (pain.008.001.08), with the
  invoices due by its collection date (never earlier than the client was told), for your
  bank's online banking. Invoices in a file wait, without reminders, until you confirm the
  money arrived; a returned debit puts its invoice back to the other payment methods, tells the
  client by mail and gives them a week to pay before reminders start again. The file
  validates against the ISO 20022 schema; send your bank a first small one before relying on it.
- Stripe keeps the payment method of a client's first checkout (the client agrees to that on
  Stripe's page); later invoices are charged to it on their due date, and the client can remove
  it in the profile. If a charge fails the invoice stays open for manual payment and a mail
  tells the client.
- Product options: extras with their own price that the client ticks when ordering (backup, a
  second IP); they appear on every invoice and reach the provisioning module.
- Event webhook: one URL of yours is told, signed, when clients, invoices, services or tickets
  change (see `docs/plugins.md`).
- Cancellation form without login at `/cancel`, linked on every page (German law, § 312k BGB):
  receipt is confirmed on screen and by mail with date and time, the team gets a list to work off.
  The same for withdrawals at `/withdraw` (the consumer's 14 days; EU directive 2023/2673).
- Admin overview with a getting-started checklist for a new installation, and search in the
  invoice, service and ticket lists (client, text or number).
- A suspension the team sets by hand (abuse, a dispute) stays until the team lifts it; only the
  billing run's own suspension for an overdue invoice ends when the invoice is paid.
- Hosting agent answers clients in their language (error messages in English and German).
- Billing cycles: monthly, quarterly, half-yearly, yearly or one-time.
- Answered tickets close by themselves after a number of days without a reply from the client (a
  setting, off by default); a later reply opens the ticket again.
- Ticket reply templates for the team (a setting; inserted into the reply with one click).
- Files on tickets (screenshots, logs; 5 MB each, served as downloads only).
- Internal notes on tickets: a tick box on the team's reply; the client neither sees the note nor
  gets a mail, and the ticket stays whose turn it was.
- The admin can set a running service's price and next due date by hand (a negotiated price, a
  free month as goodwill).
- A promise to wait: on a service the admin sets a day until which an unpaid invoice neither
  suspends nor terminates it (a client who has promised to pay); reminders still go out.
- Support staff role: answers all tickets and looks clients up, but cannot open services (logins),
  invoices, settings or anything else of the administration.
- Team notes on a client (part of the client's data export).
- News: posts at `/news`, pointed out in the client area while they are fresh.
- Help articles: the team writes and edits them, everyone reads and searches them at `/help`,
  and the form for a new ticket points there.
- Service messages: write one mail to all clients with a running service (maintenance, changes).
- Client credit: book money a client paid in advance; it pays renewals automatically and other
  invoices with one click, and a refund of such an invoice goes back to the credit. (How you
  book advance payments for VAT is between you and your tax adviser.)
- VAT by the consumer's country (EU One-Stop-Shop): list the countries and their rates in the
  settings (`FR 20`, one per line; you keep the list current). A client whose profile names a
  listed country pays the same price, with that country's VAT in it; the invoice and the
  e-invoice show the rate, and the monthly CSV has the country for your return. The country is
  what the client entered; the evidence the tax office wants for it is yours to keep.
- Reverse charge for EU business clients: they enter their VAT ID, you check it and switch it
  on for that client; their invoices are then net, without VAT, with the required note. (Shop
  prices stay gross for everyone.)
- A product can have a stock (say, the ten servers you have): each order takes one, the shop shows
  "Sold out" at zero, and an order cancelled unpaid gives its piece back.
- A product can be kept out of the shop's list and still be ordered through its link, for an
  offer made to single clients.
- Clients change a running service's plan themselves: an upgrade is billed pro rata and starts
  when paid, a downgrade starts at once. They can also change their email address (the new one
  confirms itself through a mailed link).
- With mail delivery set up, new accounts confirm their email address before they can order.
- Two-factor login with any authenticator app (TOTP), set up in the profile.
- Clients can download everything stored about them as a JSON file (profile page), and close
  their account themselves once nothing is running, unpaid or left as credit: profile, logins,
  tickets and mails are removed; invoices (and direct debit mandates) are kept, as the law requires.
- *Settings → Legal pages* links imprint, privacy policy and terms on every page; with them set,
  an order needs the client's consent.

## Languages

English is the source language; `locales/<code>.json` maps each English text to its translation
(German ships complete, and a test fails when a text is missing from it). To add a language, copy
`locales/de.json`, translate the values, set `"_language"` to the language's own name and
optionally add mail texts under `templates/mail/<code>/` (English is used otherwise).
[docs/mails.md](docs/mails.md) lists every mail, when it is sent and the values its text can use.

A variant holds only what differs from its base language: `locales/de-du.json` is German with
the informal "du" and takes everything else from `de.json`; mails work the same way
(`templates/mail/de-du/`, then `de/`, then `en/`). With `DEFAULT_LANG=de-du`, German browsers get
the informal variant unless the visitor picks the formal one.

A visitor's language comes from their choice in the navigation, else the browser's
`Accept-Language`, else `DEFAULT_LANG` (default `en`). Mails and invoice texts use the language
the client last chose. The activity log and mails to the team use `DEFAULT_LANG`.

## Extending

There is a JSON API for automation: see `docs/api.md`. For a server installation (systemd, reverse proxy,
backups) see `docs/deploy.md`.

Payment gateways and provisioning modules are plugins: see `docs/plugins.md`. Modules can also
offer the client their own actions on the service page (the agent uses this for additional
domains, mailboxes, forwarding and catch-all addresses (Postfix and Dovecot), backups with restore, a scheduled task (cron),
measuring disk usage and a new database password). The agent also enforces a product's disk space (`{"disk_mb": 25000}` in the module
configuration) with filesystem quotas. Provisioning modules can be separate programs in any
language, called over signed HTTP.

## Not there yet

A registrar module (the protocol carries what one needs, see `docs/plugins.md`), an importer that
reads another system's database directly (clients and services move in from CSV files, see
`docs/deploy.md`), webmail and a spam filter for the agent's mailboxes,
multiple currencies, ZUGFeRD (the PDF files are plain PDFs; the e-invoice is the separate
XRechnung file).
