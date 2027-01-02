# JSON API

For automation: your own scripts, monitoring, a reseller shop. Everything is under `/api/v1`.

## Authentication

Make a token in the admin area under *API tokens* and send it with every request:

    Authorization: Bearer <token>

A token acts as the admin who made it and shows up under their name in the activity log. Deleting
the token, or taking away the admin's rights, stops it at once. Without a valid token the answer is
`401`.

A token made with "May only read" answers the requests under Reading and refuses those under
Changing with `403`. It gets services without their logins: `data` is `{}` for it.

Errors are JSON, `{"error": "..."}`, with a fitting status: `400` for a request that cannot be
done (the message says why), `404` for unknown ids, `500` for our bugs.

## Reading

| Request | Returns |
|---|---|
| `GET /api/v1/clients?page=1&q=text` | `{rows, page, has_next}`; `q` (optional) searches name, company and email |
| `GET /api/v1/clients/12` | One client as in the list, plus `credit_cents` (the credit they have with you) |
| `GET /api/v1/products` | `{rows}` |
| `GET /api/v1/services?status=active&client=12&page=1` | `{rows, page, has_next, status, q}` |
| `GET /api/v1/services/7` | One service as in the list |
| `GET /api/v1/invoices?status=unpaid&client=12&page=1` | same shape |
| `GET /api/v1/invoices/45` | One invoice as in the list, plus `items`: each line's `description`, `details` (what exactly is delivered), `amount_cents`, and for a service its `service_id` and the billed `period_start` and `period_end` |
| `GET /api/v1/tickets?status=open&client=12&page=1` | same shape |
| `GET /api/v1/tickets/9` | One ticket as in the list, plus `messages` from oldest to newest: `id`, `user_id`, `from_client`, `internal` (true for a note among staff that the client does not see), `body`, `created_at`, and `file_name` when the message is an attached file (the file itself is on the ticket page) |

Lists come newest first, 50 per page. `status` and `client` are optional filters, and so is
`q`: part of the client's name or email or of the row's own text (product, domain, ticket
subject), or its number (`q=RE-00012` and `q=12` both find invoice 12). Money is in
cents (`total_cents`), dates are ISO text (`2026-01-31`). Invoices carry the printed number in
`number`; a cancellation document has `cancels` set to the invoice it cancels.
A product's `stock` says how many more can be ordered; `-1` means no limit.

For invoices, `status=past+due` lists the unpaid ones whose due date has passed; in the rows
they read `unpaid` like the others.

## Changing

| Request | Does |
|---|---|
| `POST /api/v1/clients` with `{"name": "Ada Example", "email": "ada@example.com"}` | Creates a client; returns `{"client_id": 12}`. Optional: `company`, `address`, `vat_id`, `country` (two letters), `lang`. The client has no password yet and sets one through "forgot password" on the login page. An address that is registered already is refused |
| `POST /api/v1/orders` with `{"client_id": 12, "product_id": 3, "label": "example.org"}` | Orders a product for a client; returns `{"invoice_id": 45}`. `label` answers the product's question, if it has one; `"options": [1, 4]` (optional) books product options by id (the ids are on the admin's product page) |
| `POST /api/v1/tickets` with `{"client_id": 12, "subject": "Maintenance on Saturday", "message": "Your server moves."}` | Opens a ticket with a client, who gets it by mail and can answer; returns `{"ticket_id": 8}`. Not for team members or closed accounts (`404`) |
| `POST /api/v1/tickets/9/reply` with `{"message": "The disk has room again.", "close": true}` | Answers a ticket as the token's admin; the client gets it by mail. `close` is optional and closes the ticket with the answer. Returns `{"ticket_id": 9, "status": "closed"}` |
| `POST /api/v1/invoices/45/paid` | Marks an unpaid invoice paid and activates what it pays for. Doing it twice is harmless |
| `POST /api/v1/invoices` with `{"client_id": 12, "description": "Two hours of migration", "amount_cents": 15000}` | Writes a one-off invoice for a client and mails it; returns `{"invoice_id": 46}`. The amount is gross, like in the admin's form, and at most a billion |
| `POST /api/v1/invoices/45/cancel` | Cancels an unpaid invoice and writes the cancellation document |
| `POST /api/v1/invoices/45/refund` | The same for a paid invoice. A Stripe payment is sent back by Stripe and one from the client's credit goes back there; other money you send back yourself. Both answer 400 if the invoice is not in that state |
| `POST /api/v1/invoices/45/refund-part` with `{"cents": 300, "reason": "Outage on 3 January"}` | Gives back part of a paid invoice (gross amount) with a correction document; the invoice stays paid. Returns `{"id": 45, "document_id": 46, "money_sent": true}`; `money_sent` false means you send the money back yourself |
| `POST /api/v1/services/7/suspend` | Runs a service action through its module: `create`, `suspend`, `unsuspend`, `terminate`, `password` |

A `suspend` sent here counts as set by the team, like the button on the admin page: a payment
does not lift it and the billing run does not end the service; only `unsuspend` (or `terminate`)
does. Do not use it to suspend for unpaid invoices: the billing run does that itself.

Example:

    curl -H "Authorization: Bearer $TOKEN" https://billing.example.com/api/v1/invoices?status=unpaid
    curl -X POST -H "Authorization: Bearer $TOKEN" https://billing.example.com/api/v1/invoices/45/paid

## Credit

`POST /api/v1/clients/12/credit` with `{"cents": 500, "note": "Prepaid by transfer"}` books credit
for a client, for a payment system of your own. Negative `cents` take credit back out; the balance
never goes below zero (`400`). A closed account takes no credit (`400`). One booking is a million at most. The answer is `{"client_id": 12, "credit_cents": 500}`.

`GET /api/v1/clients/12/credit` answers the same without booking anything.

    curl -X POST -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
         -d '{"cents": 500, "note": "Prepaid by transfer"}' https://billing.example.com/api/v1/clients/12/credit
