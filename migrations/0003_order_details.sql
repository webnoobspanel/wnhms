ALTER TABLE products ADD COLUMN ask TEXT NOT NULL DEFAULT '';            -- question asked at order, e.g. "Domain"; '' = none
ALTER TABLE products ADD COLUMN setup_cents INTEGER NOT NULL DEFAULT 0;  -- one-time fee on the first invoice
ALTER TABLE services ADD COLUMN label TEXT NOT NULL DEFAULT '';          -- the client's answer, handed to the module
ALTER TABLE invoices ADD COLUMN reminders INTEGER NOT NULL DEFAULT 0;    -- payment reminders sent so far

CREATE TABLE activity (
    id      INTEGER PRIMARY KEY,
    at      TEXT NOT NULL DEFAULT (datetime('now')),
    user_id INTEGER REFERENCES users(id),   -- who did it; NULL = the system (billing run, webhook)
    text    TEXT NOT NULL
);
