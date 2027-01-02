-- A suspension the team set by hand (abuse, a dispute): paying an invoice does not lift it.
ALTER TABLE services ADD COLUMN held INTEGER NOT NULL DEFAULT 0;
