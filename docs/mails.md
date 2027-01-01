# Mails

Every mail is a plain text file: `templates/mail/<language>/<name>.txt`. The first line is the
subject, the rest (after an empty line) the text.

To change a text, do not edit the built-in file: put your own under the same path into your
theme, `themes/<theme>/templates/mail/<language>/<name>.txt` (see "Themes" in the README). A
theme holds only the mails it changes; an update of webnoobs then leaves them alone. Templates
are read once, so restart the server after editing one.

Which file is used for a recipient: the one of their language, else of its base language (for a
variant such as `de-du` that is `de`), else the English one. At each step the theme's file comes
before the built-in one. So a new language needs only the mails you have translated.

The templates use the same syntax as the pages ([MiniJinja](https://docs.rs/minijinja)):
`{{ value }}`, `{% if … %}`, and the filters `|money` (cents to `12,34 €`) and `|date` (a date in
the recipient's notation).

Every mail can use `site` (the company name from the settings) and `base_url` (where this
installation is reached, without a slash at the end).

| File | Sent when | To | Values |
|---|---|---|---|
| `welcome` | someone registers | the new client | `name`, `token` (for the link `/verify/<token>`) |
| `password_reset` | a new password is asked for on `/forgot` | the account's address | `token` (for `/reset/<token>`) |
| `email_change` | a client enters a new email address | the new address | `name`, `token` (for `/verify/<token>`) |
| `email_change_notice` | the same moment | the old address | `name`, `new` (the new address) |
| `invoice_new` | an invoice is written (order, renewal, plan change, by hand) | the client, with the PDF | `id`, `number`, `total_cents`, `due_date`; `sepa` (the mandate's reference, when the invoice is collected by direct debit) with `creditor_id`; `saved_method` (true when the saved payment method is charged) |
| `invoice_paid` | an invoice is paid, however | the client, with the PDF | `id`, `number` |
| `invoice_reminder` | an invoice is overdue (several times, the last one marked) | the client, with the PDF | `id`, `number`, `total_cents`, `last` (true for the final reminder) |
| `invoice_cancelled` | an invoice is cancelled or refunded | the client, with the cancellation document | `number` (of the invoice), `document` (id of the cancellation document), `document_number`, `refund` (true when it was paid and the money goes back) |
| `service` | a service is created, suspended, unsuspended, terminated or changed | the client | `action` (`create`, `suspend`, `unsuspend`, `terminate`, `change`, `password`), `product`, `label` (the client's own name for it, may be empty), `service_id` |
| `ticket` | a ticket gets a message | the other side: the client, or the team's address | `id`, `subject`, `body` |
| `cancellation_received` | the public cancellation or withdrawal form is sent | the address entered there | `withdrawal` (true for a withdrawal), `name`, `contract`, `received` (date and time, UTC), and for a cancellation `extraordinary`, `wanted` (the wished date, may be empty), `reason` (may be empty) |

A value a template does not use is simply ignored; a value that is not in this list is empty.
Keep the first line short and free of line breaks: it becomes the subject.

The mails to the team (a new cancellation, a payment that fits no invoice) are not templates:
their texts are in `locales/<language>.json` like the texts of the pages.
