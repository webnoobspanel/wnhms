-- A second address that gets the mails about invoices, with the PDF: the client's bookkeeping.
ALTER TABLE users ADD COLUMN invoice_email TEXT NOT NULL DEFAULT '';
