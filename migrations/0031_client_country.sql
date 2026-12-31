-- Where a client sits, as a two-letter code; empty means the company's own country.
ALTER TABLE users ADD COLUMN country TEXT NOT NULL DEFAULT '';
