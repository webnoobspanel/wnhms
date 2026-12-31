-- EU business clients with a checked VAT ID are invoiced net; the recipient owes the VAT.
ALTER TABLE users ADD COLUMN vat_id TEXT NOT NULL DEFAULT '';
ALTER TABLE users ADD COLUMN reverse_charge INTEGER NOT NULL DEFAULT 0;   -- set by the admin after checking vat_id
ALTER TABLE invoices ADD COLUMN reverse_charge INTEGER NOT NULL DEFAULT 0;
