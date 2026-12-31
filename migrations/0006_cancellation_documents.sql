-- An issued invoice is never edited or deleted. Cancelling it writes a cancellation document:
-- an invoice of its own with the amounts negated, pointing at the original.
ALTER TABLE invoices ADD COLUMN cancels INTEGER REFERENCES invoices(id);
-- Seller and buyer as they were when the invoice was closed (paid or cancelled), as JSON.
-- '' while the invoice is open: it then shows the current details.
ALTER TABLE invoices ADD COLUMN parties TEXT NOT NULL DEFAULT '';
