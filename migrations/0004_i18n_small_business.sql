ALTER TABLE users ADD COLUMN lang TEXT NOT NULL DEFAULT '';               -- '' = install default; used for mails
-- German Kleinunternehmerregelung (§ 19 UStG): no VAT is charged and the invoice has to say so.
-- Stored per invoice so old invoices stay correct when the business later starts charging VAT.
ALTER TABLE invoices ADD COLUMN small_business INTEGER NOT NULL DEFAULT 0;

-- What exactly was delivered, and when: copied from the product when the invoice is written,
-- so later product edits don't rewrite old invoices.
ALTER TABLE invoice_items ADD COLUMN details TEXT NOT NULL DEFAULT '';   -- the product's description (one feature per line)
ALTER TABLE invoice_items ADD COLUMN period_end TEXT;                    -- last day of the billed period
