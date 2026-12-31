-- Client credit as a ledger: the balance is the sum. Positive = money the client has with us.
CREATE TABLE credits (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id),
    amount_cents INTEGER NOT NULL,
    note TEXT NOT NULL,
    invoice_id INTEGER UNIQUE REFERENCES invoices(id),   -- the invoice this entry paid; at most once
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE INDEX credits_user ON credits(user_id);
