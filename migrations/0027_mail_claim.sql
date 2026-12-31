-- Set while a sender has picked a mail up, so that two senders running at the same moment (the
-- background job, the "run now" button, `webnoobs cron`) never send the same mail twice.
ALTER TABLE emails ADD COLUMN sending_since TEXT;
