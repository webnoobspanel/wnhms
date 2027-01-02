-- When a client last asked for a link to a new email address, so that it is one per five minutes.
ALTER TABLE users ADD COLUMN email_change_at TEXT NOT NULL DEFAULT '';
