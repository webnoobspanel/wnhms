-- An invoice item that pays for an upgrade: once the invoice is paid, the item's service moves
-- to this product.
ALTER TABLE invoice_items ADD COLUMN upgrade_to INTEGER REFERENCES products(id);
