-- The admin's promise to wait: until this day the billing run neither suspends nor terminates
-- the service for an unpaid invoice. '' = no such promise.
ALTER TABLE services ADD COLUMN grace_until TEXT NOT NULL DEFAULT '';
