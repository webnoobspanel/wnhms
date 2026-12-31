-- A new email address a client asked for; it replaces `email` once they open the link mailed to it.
ALTER TABLE users ADD COLUMN pending_email TEXT NOT NULL DEFAULT '';
