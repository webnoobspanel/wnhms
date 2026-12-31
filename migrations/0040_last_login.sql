-- When the account last signed up or logged in itself; empty: never since this was added.
ALTER TABLE users ADD COLUMN last_login_at TEXT NOT NULL DEFAULT '';
