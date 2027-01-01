-- Who on the team looks after a ticket, so two people do not answer the same one. NULL = nobody yet.
ALTER TABLE tickets ADD COLUMN assigned_to INTEGER REFERENCES users(id);
