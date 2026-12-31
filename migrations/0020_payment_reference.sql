-- The gateway's reference of the payment that paid an invoice (Stripe: the payment intent),
-- needed to send the money back through the gateway.
ALTER TABLE invoices ADD COLUMN payment_ref TEXT NOT NULL DEFAULT '';
