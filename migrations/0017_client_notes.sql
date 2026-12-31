-- The team's own notes about a client, shown on the admin's client page.
ALTER TABLE users ADD COLUMN notes TEXT NOT NULL DEFAULT '';
