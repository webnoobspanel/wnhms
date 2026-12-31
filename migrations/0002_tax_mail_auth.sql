CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);

ALTER TABLE users ADD COLUMN company TEXT NOT NULL DEFAULT '';
ALTER TABLE users ADD COLUMN address TEXT NOT NULL DEFAULT '';

-- Prices are gross. The VAT contained in an invoice is fixed when the invoice is created.
ALTER TABLE invoices ADD COLUMN tax_cents INTEGER NOT NULL DEFAULT 0;
ALTER TABLE invoices ADD COLUMN tax_rate_bp INTEGER NOT NULL DEFAULT 0;   -- 1900 = 19 %

ALTER TABLE products ADD COLUMN config TEXT NOT NULL DEFAULT '{}';        -- JSON handed to the provisioning module
ALTER TABLE services ADD COLUMN data TEXT NOT NULL DEFAULT '{}';          -- JSON returned by the module (login, IP, ...)
ALTER TABLE services ADD COLUMN cancel_at_period_end INTEGER NOT NULL DEFAULT 0;

-- Sessions now store sha256(token), so a leaked database can't be used to log in.
DELETE FROM sessions;

CREATE TABLE password_resets (
    token_hash TEXT PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    expires_at TEXT NOT NULL
);

CREATE TABLE login_failures (email TEXT NOT NULL COLLATE NOCASE, at TEXT NOT NULL DEFAULT (datetime('now')));
CREATE INDEX login_failures_email ON login_failures (email, at);

-- Outbox: rows are written in the same transaction as the event and sent by a background task.
CREATE TABLE emails (
    id         INTEGER PRIMARY KEY,
    to_addr    TEXT NOT NULL,
    subject    TEXT NOT NULL,
    body       TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    sent_at    TEXT,
    attempts   INTEGER NOT NULL DEFAULT 0,
    last_error TEXT
);

CREATE INDEX services_user ON services (user_id);
CREATE INDEX invoices_user ON invoices (user_id);
CREATE INDEX invoice_items_invoice ON invoice_items (invoice_id);
CREATE INDEX tickets_user ON tickets (user_id);
CREATE INDEX ticket_messages_ticket ON ticket_messages (ticket_id);
