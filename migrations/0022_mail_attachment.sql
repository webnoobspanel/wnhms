-- A mail about an invoice carries that invoice as a PDF file, made when the mail is sent.
ALTER TABLE emails ADD COLUMN invoice_id INTEGER REFERENCES invoices(id);
