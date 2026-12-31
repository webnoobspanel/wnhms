-- Shop categories: products with the same category are listed under one heading.
ALTER TABLE products ADD COLUMN category TEXT NOT NULL DEFAULT '';

-- Promo codes take a percentage off the first invoice of an order.
CREATE TABLE promo_codes (
    code TEXT PRIMARY KEY COLLATE NOCASE,
    percent INTEGER NOT NULL CHECK (percent BETWEEN 1 AND 100),
    max_uses INTEGER NOT NULL DEFAULT 0,   -- 0 = unlimited
    uses INTEGER NOT NULL DEFAULT 0,
    active INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
