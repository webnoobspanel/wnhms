-- Set when the client was told that their credit is low; cleared when it is above the mark again.
ALTER TABLE users ADD COLUMN credit_warned INTEGER NOT NULL DEFAULT 0;
