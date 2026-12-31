-- The public form also takes withdrawals from a contract (the consumer's 14 days after ordering;
-- EU directive 2023/2673 asks for an online withdrawal function). 1 = withdrawal, 0 = cancellation.
ALTER TABLE cancellations ADD COLUMN withdrawal INTEGER NOT NULL DEFAULT 0;
