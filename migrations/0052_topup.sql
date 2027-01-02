-- A credit top-up is a request for payment in the invoice list: paying it books credit.
ALTER TABLE invoices ADD COLUMN topup INTEGER NOT NULL DEFAULT 0;
