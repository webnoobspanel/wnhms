-- A payment method the client saved at an online gateway; due invoices are charged to it.
ALTER TABLE users ADD COLUMN pay_gateway TEXT NOT NULL DEFAULT '';
ALTER TABLE users ADD COLUMN pay_customer TEXT NOT NULL DEFAULT '';   -- the gateway's reference
ALTER TABLE invoices ADD COLUMN charge_tried INTEGER NOT NULL DEFAULT 0;
