# Plugins

There are two kinds of plugins. Both are small.

## Provisioning modules over HTTP (any language)

A provisioning module creates, suspends, unsuspends and terminates whatever a product sells:
a hosting account, a VM, a game server. It is a web service that webnoobs calls.

Setup, in the admin UI:

1. *Settings → HTTP modules*: one line per module, `name url secret`,
   e.g. `panel https://web1.example.net/agent 4f1c…` (use a long random secret).
2. On a product choose the module `http:panel`. Optional: a JSON object as module configuration
   and a question to ask at order time (e.g. "Domain").

### Request

`POST <url>` with `Content-Type: application/json`:

```json
{
  "action": "create",
  "service": {
    "service_id": 42,
    "module": "http:panel",
    "client_id": 7,
    "client_email": "kim@example.org",
    "client_name": "Kim",
    "product": "Web S",
    "label": "example.org",
    "config": { "plan": "small" },
    "data": {},
    "language": "de"
  }
}
```

- `action` is `create`, `suspend`, `unsuspend`, `terminate`, `password` (issue new login
  details and return them in `data`), `renew`, `change` or `custom` (the last three: see below).
- `label` is the client's answer to the product's question, `config` the product's module
  configuration (plus `"options": ["Backup", …]` if the client booked options of the product), `data` whatever your module returned earlier for this service.
- `language` is the language of whoever asked for the action (`en`, `de`, `de-du` for informal
  German, ...). Write error messages a client may read in it, if you can.
- Actions may be repeated (an admin retries after a failure), so make them idempotent.

### Authentication

Every request carries `X-Webnoobs-Signature: t=<unix time>,v1=<hex>`. The hex value is
HMAC-SHA256 over `<t>.<raw body>` with the shared secret. Verify it in constant time and refuse
requests whose `t` is more than 5 minutes off. Test vector: secret `secret`, time `1700000000`,
body `{}` gives `v1=b8569b78799ff9e3cbff0fc2d63a33a2b57f3282abd07c37ae5e8e7d79a5f163`.

In shell:

```sh
printf '%s.%s' "$t" "$body" | openssl dgst -sha256 -hmac "$secret" -r | cut -d' ' -f1
```

Rust modules can use the `webnoobs-module` crate (`signature_ok`, `Request`, `Response`).

### Response

- Success: any 2xx. The body may be `{"data": {…}}`; that object replaces the service's stored data
  and is shown to the client on the service page as a key/value list (login name, IP address, …).
  Without `data`, the stored data stays.
- Failure: any other status with a plain-text message. The service keeps its state and the
  action can be retried from the service page.
  - Status `400`: the message is worded for the client ("This domain is already in use") and a
    client who started the action gets to read it. Put nothing in it they should not see.
  - Any other status: the message is for the team (admin pages, the API and the log show it). A
    client who started the action reads a neutral sentence instead, so a command line, a path or
    another client's name in it does no harm.

The timeout is 120 seconds.

### Renewals and domains

Each time a running service is paid for another period the module gets the action `renew`.
Hosting modules have nothing to do then: answer 2xx. (Answer 2xx to every action you do not
handle; an error shows up in the admin's activity log as a failed provisioning.)

This is what makes a domain registrar an ordinary module: a yearly product that asks for the
"Domain", with `create` registering it (or starting the transfer) at your registrar's API,
`renew` renewing it there for the year that was just paid, and `terminate` letting it expire.
Return the name servers or the transfer state in `data`, and offer things like "change name
servers" as actions for the client (below). Checking whether a name is free before the order
is not part of the protocol yet.

### Plan changes

When a client moves a service to another product of the same module, the module gets the action
`change` with the new product's name and `config` in `service`. Adjust limits or the plan; an
error status leaves the service on its old product.

### Actions for the client

A module can let the client do things themselves from the service page: add a domain, restart a
VM, change a PHP version. It offers them under the reserved key `_actions` in its `data`:

```json
{ "data": { "Domain": "example.org",
            "_actions": [ { "name": "add-domain", "label": "Add a domain", "ask": "Domain" },
                          { "name": "restart", "label": "Restart" } ] } }
```

Each entry becomes a button on the page of an active service, with a text field if `ask` is
set. Pressing it sends the module the action `custom` with `service.custom_action` (the name)
and `service.custom_input` (what the client typed, at most 2000 characters, never trusted: check
it). Answer as for any action: new `data` to store (include `_actions` again), or status
`400` with a message the client gets to read (any other error status is shown to the team only). Keys starting with `_` are not shown to the
client. Only names the stored `_actions` list offers are ever sent.

## Event webhook (any language)

To react to what happens in webnoobs (send a chat message for a new ticket, feed your
bookkeeping when an invoice is paid), set "Event webhook" in the settings to a URL of yours and
choose a secret. webnoobs then sends each event as a `POST` with a JSON body:

    {"id": 17, "event": "invoice.paid", "created_at": "2026-01-31 12:00:00",
     "data": {"invoice_id": 45, "client_id": 12, "status": "paid"}}

| Event | `data` |
|---|---|
| `client.created` | `client_id` |
| `client.updated` | `client_id`. Email, name, company, address, VAT id or country changed. The values are not sent; look the client up with `GET /api/v1/clients?q=` |
| `client.closed` | `client_id`. The account was closed and its personal data removed: delete what you keep about this client |
| `credit.booked` | `credit_id`, `client_id`, `amount_cents` (positive: the client now has this with you; negative: spent on an invoice or taken back), `invoice_id` (the invoice it paid, else null) |
| `invoice.created`, `invoice.paid`, `invoice.cancelled` | `invoice_id`, `client_id`, `status`; on `invoice.created` also `cancels` (set on a cancellation document) |
| `service.created`, `service.active`, `service.suspended`, `service.cancelled`, `service.pending` | `service_id`, `client_id`, `product_id`, `status` |
| `service.cancel_requested`, `service.cancel_withdrawn` | the same. The client asked for the service to end with its paid period, or took that back |
| `service.plan_changed` | the same, with the new `product_id`. If the module refuses the change it is undone, and a second event carries the old product again |
| `ticket.created` | `ticket_id`, `client_id` |
| `ticket.message` | `ticket_id`, `author_id` |
| `ticket.closed`, `ticket.reopened` | `ticket_id`, `client_id`. Closed by either side or by itself; reopened when someone writes into a closed ticket |
| `cancellation.received` | `cancellation_id`, `client_id` (null if no client has that address) |
| `test.ping` | nothing. Sent by the button on the admin's "Webhook events" page, to try your receiver |

Events carry ids, not personal data; read the details through the [API](api.md). `data` is an
object; only a row damaged in the database goes out as it is, as a text value.

- The call is signed like the calls to provisioning modules (see "Authentication" above), in the
  header `X-Webnoobs-Signature`, with your secret. Check it.
- Answer with a 2xx status within 10 seconds. Anything else is tried again with growing pauses,
  12 times over about 10 hours; later events wait meanwhile, so they arrive in order.
- An event can arrive twice (your answer got lost): use `id` to notice.
- The admin's "Webhook events" page lists the latest 100 events with when each was sent or how
  often it was tried. After 12 failed tries an event is given up and the ones behind it go on.
  The button "Send the waiting events again now" on that page makes every unsent event due
  again, also the given-up ones, once your receiver is repaired.

## Built-in plugins (Rust)

Payment gateways, and modules that should ship inside the binary, implement a trait in
`src/plugins.rs` and are added to `Plugins::builtin()`.

- `Gateway`: `enabled` says whether it is configured. Offline gateways return `instructions`
  (see `BankTransfer`). Online gateways return `online() == true`, create a hosted payment page in
  `checkout` and report payments from `webhook`, which must authenticate the request itself
  (see `Stripe`). The webhook URL is `/gateways/<key>/webhook`. The core checks the reported
  amount against the invoice before marking it paid. A gateway that can keep a payment method
  returns its reference in `Payment::customer` and implements `charge` (the daily run calls it
  once for each invoice on its due date) and `forget`. One that can send money back returns the
  payment's reference in `Payment::reference` (and from `charge`) and implements `refund`, and `refund_part` if it
  can send back a part.
- `Provisioner`: one `apply(action, service, settings)` method (see `Manual`).

To try the Stripe gateway without a Stripe account, run Stripe's mock server
(`docker run -p 12111:12111 stripe/stripe-mock`) and start webnoobs with
`STRIPE_API_BASE=http://127.0.0.1:12111`; the mock checks the request against Stripe's API
description.

Settings a plugin needs are declared in `src/settings.rs` (`DEFS`) and appear in the admin UI.
