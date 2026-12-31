-- What a client has put aside to order together: one invoice for all of it.
CREATE TABLE cart (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users(id),
    product_id INTEGER NOT NULL REFERENCES products(id),
    label      TEXT NOT NULL DEFAULT '',     -- the answer to the product's question (domain, ...)
    options    TEXT NOT NULL DEFAULT '[]',   -- JSON array of product_options ids
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
