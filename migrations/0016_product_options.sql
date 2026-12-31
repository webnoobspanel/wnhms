-- Extras a client can tick when ordering a product ("+ backup", "+ second IP"), each with a price
-- per billing period.
CREATE TABLE product_options (
    id INTEGER PRIMARY KEY,
    product_id INTEGER NOT NULL REFERENCES products(id),
    name TEXT NOT NULL,
    price_cents INTEGER NOT NULL,
    active INTEGER NOT NULL DEFAULT 1
);
-- What was ticked, as it was then: [{"name": ..., "price": cents}]. The service's price includes it.
ALTER TABLE services ADD COLUMN options TEXT NOT NULL DEFAULT '[]';
