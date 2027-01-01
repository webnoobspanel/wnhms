-- A paid plan change the module refused: the billing run tries it again until it goes through.
ALTER TABLE invoice_items ADD COLUMN upgrade_failed INTEGER NOT NULL DEFAULT 0;
