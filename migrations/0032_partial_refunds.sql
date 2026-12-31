-- A correction document gives back part of a paid invoice: like a cancellation document it
-- names the invoice in `cancels`, but the invoice stays paid.
ALTER TABLE invoices ADD COLUMN partial INTEGER NOT NULL DEFAULT 0;
