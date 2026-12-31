-- no-transaction
-- Quarterly and half-yearly billing. SQLite cannot change a CHECK, so the products table is
-- rebuilt (the way sqlite.org/lang_altertable.html describes): foreign keys have to be off for
-- that, and that switch only works outside a transaction, hence the first line.
PRAGMA foreign_keys = OFF;
BEGIN;
CREATE TABLE products_new (
    id          INTEGER PRIMARY KEY,
    name        TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    price_cents INTEGER NOT NULL CHECK (price_cents >= 0),
    cycle       TEXT NOT NULL CHECK (cycle IN ('once', 'monthly', 'quarterly', 'half-yearly', 'yearly')),
    module      TEXT NOT NULL,          -- key of the provisioning plugin
    active      INTEGER NOT NULL DEFAULT 1,
    config      TEXT NOT NULL DEFAULT '{}',
    ask         TEXT NOT NULL DEFAULT '',
    setup_cents INTEGER NOT NULL DEFAULT 0,
    category    TEXT NOT NULL DEFAULT ''
);
INSERT INTO products_new (id, name, description, price_cents, cycle, module, active, config, ask, setup_cents, category)
    SELECT id, name, description, price_cents, cycle, module, active, config, ask, setup_cents, category FROM products;
DROP TABLE products;
ALTER TABLE products_new RENAME TO products;
COMMIT;
PRAGMA foreign_keys = ON;
