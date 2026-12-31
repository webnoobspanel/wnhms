-- A file attached to a ticket message (a screenshot, a log). Kept in the database, so the
-- one-file backup has everything and closing an account deletes it with the message.
ALTER TABLE ticket_messages ADD COLUMN file_name TEXT NOT NULL DEFAULT '';
ALTER TABLE ticket_messages ADD COLUMN file BLOB;
