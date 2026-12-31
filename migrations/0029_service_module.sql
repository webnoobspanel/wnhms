-- A service stays with the module (the server) that created it, whatever its product points at later.
ALTER TABLE services ADD COLUMN module TEXT NOT NULL DEFAULT '';
UPDATE services SET module = (SELECT module FROM products WHERE id = product_id);
