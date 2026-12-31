-- What a client wants named on e-invoices: the Leitweg-ID of a public authority, or an order number.
ALTER TABLE users ADD COLUMN buyer_reference TEXT NOT NULL DEFAULT '';
