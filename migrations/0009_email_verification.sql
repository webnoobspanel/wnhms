-- New accounts confirm their email address through a mailed link before they can order.
ALTER TABLE users ADD COLUMN email_verified INTEGER NOT NULL DEFAULT 0;
ALTER TABLE users ADD COLUMN verify_hash TEXT NOT NULL DEFAULT '';   -- hash of the link's token
UPDATE users SET email_verified = 1;                                -- accounts from before this existed
