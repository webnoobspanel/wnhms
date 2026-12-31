-- SEPA direct debit: mandates given by clients and the collection files made for the bank.
CREATE TABLE mandates (
    id INTEGER PRIMARY KEY,               -- the mandate reference is made from this
    user_id INTEGER NOT NULL REFERENCES users(id),
    iban TEXT NOT NULL,
    holder TEXT NOT NULL,
    signed_at TEXT NOT NULL DEFAULT (datetime('now')),
    revoked_at TEXT
);
CREATE INDEX mandates_user ON mandates(user_id);
CREATE TABLE sepa_files (
    id INTEGER PRIMARY KEY,
    collect_on TEXT NOT NULL,
    xml TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
-- NULL: not in a file yet. A file's id: being collected. 0: a debit failed, the client pays another way.
ALTER TABLE invoices ADD COLUMN sepa_file_id INTEGER;
