# JSON API

For automation: your own scripts, monitoring, a reseller shop. Everything is under `/api/v1`.

## Authentication

Make a token in the admin area under *API tokens* and send it with every request:

    Authorization: Bearer <token>

A token acts as the admin who made it and shows up under their name in the activity log. Deleting
the token, or taking away the admin's rights, stops it at once. Without a valid token the answer is
`401`.

Errors are JSON, `{"error": "..."}`, with a fitting status: `400` for a request that cannot be
done (the message says why), `404` for unknown ids, `500` for our bugs.

## Reading

| Request | Returns |
|---|---|
| `GET /api/v1/clients?page=1&q=text` | `{rows, page, has_next}`; `q` (optional) searches name, company and email |
| `GET /api/v1/products` | `{rows}` |
| `GET /api/v1/services?status=active&client=12&page=1` | `{rows, page, has_next, status, q}` |
| `GET /api/v1/invoices?status=unpaid&client=12&page=1` | same shape |
| `GET /api/v1/tickets?status=open&client=12&page=1` | same shape |
| `GET /api/v1/tickets/9` | One ticket as in the list, plus `messages` from oldest to newest: `id`, `user_id`, `from_client`, `body`, `created_at`, and `file_name` when the message is an attached file (the file itself is on the ticket page) |

Lists come newest first, 50 per page. `status` and `client` are optional filters, and so is
`q`: part of the client's name or email or of the row's own text (product, domain, ticket
subject), or its number (`q=RE-00012` and `q=12` both find invoice 12). Money is in
cents (`total_cents`), dates are ISO text (`2026-01-31`). Invoices carry the printed number in
`number`; a cancellation document has `cancels` set to the invoice it cancels.

## Changing

| Request | Does |
|---|---|
| `POST /api/v1/orders` with `{"client_id": 12, "product_id": 3, "label": "example.org"}` | Orders a product for a client; returns `{"invoice_id": 45}`. `label` answers the product's question, if it has one; `"options": [1, 4]` (optional) books product options by id (the ids are on the admin's product page) |
| `POST /api/v1/tickets` with `{"client_id": 12, "subject": "Maintenance on Saturday", "message": "Your server moves."}` | Opens a ticket with a client, who gets it by mail and can answer; returns `{"ticket_id": 8}`. Not for team members or closed accounts (`404`) |
| `POST /api/v1/tickets/9/reply` with `{"message": "The disk has room again.", "close": true}` | Answers a ticket as the token's admin; the client gets it by mail. `close` is optional and closes the ticket with the answer. Returns `{"ticket_id": 9, "status": "closed"}` |
| `POST /api/v1/invoices/45/paid` | Marks an unpaid invoice paid and activates what it pays for. Doing it twice is harmless |
| `POST /api/v1/invoices/45/cancel` | Cancels an unpaid invoice and writes the cancellation document |
| `POST /api/v1/invoices/45/refund` | The same for a paid invoice. A Stripe payment is sent back by Stripe; other money you send back yourself |
| `POST /api/v1/services/7/suspend` | Runs a service action through its module: `create`, `suspend`, `unsuspend`, `terminate`, `password` |

Example:

    curl -H "Authorization: Bearer $TOKEN" https://billing.example.com/api/v1/invoices?status=unpaid
    curl -X POST -H "Authorization: Bearer $TOKEN" https://billing.example.com/api/v1/invoices/45/paid
